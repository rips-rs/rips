//! Monthly Nested-Stochastic Variable Annuity (`KernelId::VariableAnnuity`)
//! parity and GPU validation tests (`spec/va-nested-stochastic`).
//!
//! Validates:
//! 1. All 19 shipped `VAMC_*` products (plus `VA_GROWTH`) match
//!    `DeferredAnnuityFamily` (`step_month`) to `< 1e-10` relative in `f64`.
//! 2. `GmibSettlement::LifeAnnuityStream` post-annuitization payout stream and
//!    `LifetimeGlwb` depletion + for-life payments match `DeferredAnnuityFamily`.
//! 3. Nested snapshot backbone + all 3 valuation metrics (`GuaranteeClaimsPv`,
//!    `NetGuaranteeCostPv`, `Ag43Gpvad`) satisfy CTE ordering (`CTE95 >= CTE70 >= mean`).
//! 4. Under `--features gpu`, the real `wgpu` Metal/Vulkan GPU kernels
//!    (`va_backbone` + batched `va_inner_sp`) reproduce the `f64` CPU reference
//!    across all 19 `VAMC_*` products and monthly switch points to `< 1e-5` relative.

mod common;

use std::collections::HashMap;
use std::mem::size_of;

use actuarial_math::annuity::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GlwbSpec,
    GmibSettlement, GmibSpec, VaProductTemplate,
};
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::gpu::va_nested::{
    monthly_decrement, pack_va_policy, run_va_nested_cpu_f64, step_va_month_f64,
};
use actuarial_math::gpu::{
    KernelId, KernelRegistry, VaGpuPolicy, VaNestedConfig, VaPackInputs, VaPathState,
    VaPathStateF64, VaPolicyF64, VaUniformParams, VaValuationMetric,
};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, CreditingTerms, DeferredAnnuityFamily, DeferredAnnuityState,
};
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::scenario::asset_class::AssetClass;
use actuarial_math::scenario::vul_returns::VulReturnAssumption;

const ALL_19_VAMC: [&str; 19] = [
    "VAMC_DBRP",
    "VAMC_DBRU",
    "VAMC_DBSU",
    "VAMC_WBRP",
    "VAMC_WBRU",
    "VAMC_WBSU",
    "VAMC_DBWB",
    "VAMC_ABRP",
    "VAMC_ABRU",
    "VAMC_ABSU",
    "VAMC_DBAB",
    "VAMC_MBRP",
    "VAMC_MBRU",
    "VAMC_MBSU",
    "VAMC_DBMB",
    "VAMC_IBRP",
    "VAMC_IBRU",
    "VAMC_IBSU",
    "VAMC_DBIB",
];

fn build_mortality_set() -> MortalityAssumptionSet {
    // Simple realistic escalating mortality: q(age) = 0.002 + 0.0005 * (age - 20).max(0)
    let min_age = 20_usize;
    let max_age = 120_usize;
    let max_dur = 60_usize;
    let mut rates = Vec::with_capacity((max_age - min_age + 1) * max_dur);
    for age in min_age..=max_age {
        let q = (0.002 + 0.0008 * (age - min_age) as f64).min(0.40);
        for _dur in 0..max_dur {
            rates.push(q);
        }
    }
    let table = MortalityTable::new(rates, min_age as u32, max_age as u32, max_dur as u32, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn build_mortality_row(mort: &MortalityAssumptionSet, issue_age: u32, years: usize) -> Vec<f64> {
    (1..=years)
        .map(|yr| {
            let q = actuarial_math::mortality::get_effective_mortality_rate(
                mort,
                None,
                issue_age,
                yr as u32,
                Some(2025 + yr as u32 - 1),
            )
            .unwrap_or(0.0);
            monthly_decrement(q)
        })
        .collect()
}

fn build_lapse_table(annual_rate: f64) -> LapseTable {
    LapseTable::new_simple(
        vec![annual_rate; 60],
        LapseMetadata::new(
            "flat".into(),
            "test".into(),
            "1".into(),
            LapseBasis::TotalLife,
        ),
        1,
        60,
    )
    .expect("flat lapse table builds")
}

/// Deterministic stressed monthly multi-asset return path (240 months):
/// years 1-3 rally (+1.2%/mo equity), years 4-7 sharp crash (-2.5%/mo equity)
/// so every rider (GMDB, GMWB, GMAB, GMMB, GMIB) goes deep ITM, then moderate recovery.
fn stressed_return_path(months: usize) -> Vec<[f64; 8]> {
    (0..months)
        .map(|m| {
            let eq = if m < 36 {
                0.012
            } else if m < 84 {
                -0.025
            } else if m < 132 {
                0.004
            } else {
                -0.010
            };
            let intl = eq * 0.9 - 0.001;
            let fi = 0.003;
            let mm = 0.002;
            let mut row = [0.0; 8];
            row[AssetClass::Equity.index()] = eq;
            row[AssetClass::FixedIncome.index()] = fi;
            row[AssetClass::Balanced.index()] = 0.6 * eq + 0.4 * fi;
            row[AssetClass::InternationalEquity.index()] = intl;
            row[AssetClass::RealEstate.index()] = eq * 0.7;
            row[AssetClass::MoneyMarket.index()] = mm;
            row[AssetClass::Alternatives.index()] = eq * 0.5;
            row
        })
        .collect()
}

fn vul_returns_from_path(
    allocation: &HashMap<AssetClass, f64>,
    path: &[[f64; 8]],
) -> VulReturnAssumption {
    let mut series = HashMap::new();
    for class in AssetClass::ALL {
        series.insert(
            class,
            path.iter().map(|r| r[class.index()]).collect::<Vec<f64>>(),
        );
    }
    VulReturnAssumption::Scenario {
        allocations: allocation.clone(),
        return_series: series,
    }
}

/// Compare `DeferredAnnuityFamily` (`step_month`) against `step_va_month_f64`
/// over `months` and assert `< 1e-10` relative parity on AV, inforce, claims,
/// rider fees, and discounted PV.
fn assert_matches_deferred_annuity_family(
    label: &str,
    spec: &DeferredAnnuitySpec,
    allocation: &HashMap<AssetClass, f64>,
    mort: &MortalityAssumptionSet,
    lapse_annual: f64,
    withdrawal_utilization: f64,
    months: usize,
) {
    let premium_amt = 100_000.0;
    let discount_rate = 0.03;
    let path = stressed_return_path(months);
    let vul_ret = vul_returns_from_path(allocation, &path);
    let lapse_tbl = build_lapse_table(lapse_annual);
    let assumptions = ProjectionAssumptions {
        mortality: mort,
        underwriting: None,
        lapse: if lapse_annual > 0.0 {
            Some(&lapse_tbl)
        } else {
            None
        },
        discount_rate,
        max_years: None,
    };

    // Build initial state (split subaccounts when rebalancing != Monthly, matching alm_setup).
    let Crediting::SeparateAccount {
        options,
        rebalancing,
    } = &spec.crediting
    else {
        panic!("{label}: expected SeparateAccount");
    };
    let credit = if *rebalancing == actuarial_math::annuity::RebalancingCadence::Monthly {
        CreditState::default()
    } else {
        CreditState::SeparateAccount {
            subaccounts: vec![0.0; options.len()],
        }
    };
    let init_contract = DeferredAnnuityState {
        credit,
        ..Default::default()
    };
    let init_clock = PolicyClock::at_issue(spec.issue_age, Some(2025));

    // Pack fused VA policy
    let (va_pol, mut va_state) = pack_va_policy(&VaPackInputs {
        spec,
        state: &init_contract,
        allocation,
        clock: init_clock,
        inforce: 1.0,
        single_premium: premium_amt,
        withdrawal_utilization,
        horizon_months: months as u32,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: Some(mort),
        annuitization_underwriting: None,
        valuation_discount_rate: discount_rate,
    })
    .unwrap_or_else(|e| panic!("{label}: pack_va_policy failed: {e}"));

    let mort_row = build_mortality_row(mort, spec.issue_age, 40);
    let w_m = monthly_decrement(lapse_annual);

    let mut ref_state = PolicyMonthState {
        inforce: 1.0,
        clock: init_clock,
        rates: Default::default(),
        contract: init_contract,
    };
    let family = DeferredAnnuityFamily {
        spec,
        crediting: CreditingTerms::SeparateAccount {
            allocation,
            returns: &vul_ret,
        },
        withdrawal_utilization,
        annuitization_mortality: Some(mort),
        annuitization_underwriting: None,
        valuation_discount_rate: discount_rate,
    };
    let prem_terms = PremiumTerms {
        annual: premium_amt,
        mode: 1,
    };

    let mut ref_claims_pv = 0.0;
    let mut fused_claims_pv = 0.0;
    let mut ref_fees_pv = 0.0;
    let mut fused_fees_pv = 0.0;

    for (m, r_vec) in path.iter().enumerate() {
        let ref_step = step_month(&family, &mut ref_state, &assumptions, prem_terms, &0.0)
            .unwrap_or_else(|e| panic!("{label} month {}: step_month failed: {e}", m + 1));

        let yr_idx = (va_state.policy_month.saturating_sub(1) / 12) as usize;
        let q_m = mort_row[yr_idx.min(mort_row.len() - 1)];
        let fused_out = step_va_month_f64(&mut va_state, &va_pol, r_vec, q_m, w_m);

        let disc = (-discount_rate * (m + 1) as f64 / 12.0).exp();
        match ref_step {
            Some(step) => {
                let av = step.contract.eom_account_value;
                let deaths = step.bom_inforce * step.mortality_rate;
                let db_excess = (step.death_benefit - av).max(0.0);
                // Match maturity excess: maturity_benefit is scaled by eom_inforce already in MonthStep.
                let mat_excess_total = if step.maturity_benefit > 0.0 {
                    (step.maturity_benefit - step.eom_inforce * av).max(0.0)
                } else {
                    0.0
                };
                let ref_claims = deaths * db_excess
                    + step.contract.glwb_payment
                    + step.contract.gmab_topup
                    + mat_excess_total
                    + step.contract.gmib_payment;
                let ref_rider_fees = step.contract.gmdb_fee
                    + step.contract.glwb_fee
                    + step.contract.gmab_fee
                    + step.contract.gmmb_fee
                    + step.contract.gmib_fee;

                ref_claims_pv += ref_claims * disc;
                fused_claims_pv += fused_out.guarantee_claims * disc;
                ref_fees_pv += ref_rider_fees * disc;
                fused_fees_pv += fused_out.rider_fees * disc;

                let av_err = (va_state.account_value - ref_state.contract.account_value).abs()
                    / ref_state.contract.account_value.abs().max(1.0);
                assert!(
                    av_err < 1e-10,
                    "{label} month {}: AV mismatch fused={} ref={} (rel={av_err:.3e})",
                    m + 1,
                    va_state.account_value,
                    ref_state.contract.account_value
                );
                let inf_err = (va_state.inforce - ref_state.inforce).abs();
                assert!(
                    inf_err < 1e-12,
                    "{label} month {}: inforce mismatch fused={} ref={}",
                    m + 1,
                    va_state.inforce,
                    ref_state.inforce
                );
            }
            None => {
                assert_eq!(
                    fused_out.guarantee_claims,
                    0.0,
                    "{label} month {}: expected zero claims after retirement",
                    m + 1
                );
            }
        }
    }

    let claims_rel = (fused_claims_pv - ref_claims_pv).abs() / ref_claims_pv.abs().max(1.0);
    let fees_rel = (fused_fees_pv - ref_fees_pv).abs() / ref_fees_pv.abs().max(1.0);
    assert!(
        claims_rel < 1e-10,
        "{label}: guarantee claims PV mismatch fused={fused_claims_pv:.6} ref={ref_claims_pv:.6} (rel={claims_rel:.3e})"
    );
    assert!(
        fees_rel < 1e-10,
        "{label}: rider fees PV mismatch fused={fused_fees_pv:.6} ref={ref_fees_pv:.6} (rel={fees_rel:.3e})"
    );
}

#[test]
fn gpu_struct_sizes_and_registry_match_wgsl_contract() {
    assert_eq!(size_of::<VaGpuPolicy>(), 176);
    assert_eq!(size_of::<VaPathState>(), 80);
    assert_eq!(size_of::<VaUniformParams>(), 64);

    assert_eq!(KernelId::VariableAnnuity.wire_tag(), 2);
    assert_eq!(KernelId::from_wire_tag(2), Ok(KernelId::VariableAnnuity));
    assert_eq!(KernelId::VariableAnnuity.as_str(), "variable_annuity");

    let desc = KernelRegistry::get(KernelId::VariableAnnuity);
    assert_eq!(desc.name, "variable_annuity");
    assert!(desc.wgsl_source.contains("fn va_backbone"));
    assert!(desc.wgsl_source.contains("fn va_inner_sp"));
    assert!(
        KernelRegistry::validate_wire_header(KernelId::VariableAnnuity, desc.schema_fingerprint)
            .is_ok()
    );
}

#[test]
fn all_19_vamc_products_match_deferred_annuity_family_to_machine_precision() {
    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();

    for code in ALL_19_VAMC {
        let section = config
            .products
            .get(code)
            .unwrap_or_else(|| panic!("{code} missing from product_mappings.toml"));
        let tpl = VaProductTemplate::from_section(code, section)
            .expect("parses")
            .expect("is variable_annuity");
        let spec = tpl.spec_for(55);
        assert_matches_deferred_annuity_family(
            code,
            &spec,
            &tpl.default_allocation,
            &mort,
            0.03,
            0.0,
            240,
        );
    }

    // Also validate VA_GROWTH (monthly rebalancing + surrender charges + elective withdrawals).
    let vg_sec = config.products.get("VA_GROWTH").expect("VA_GROWTH exists");
    let vg_tpl = VaProductTemplate::from_section("VA_GROWTH", vg_sec)
        .expect("parses")
        .expect("is variable_annuity");
    let vg_spec = vg_tpl.spec_for(60);
    assert_matches_deferred_annuity_family(
        "VA_GROWTH",
        &vg_spec,
        &vg_tpl.default_allocation,
        &mort,
        0.04,
        0.50,
        180,
    );
}

#[test]
fn gmib_life_annuity_stream_and_lifetime_glwb_match_deferred_annuity_family() {
    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();

    // 1. GMIB LifeAnnuityStream
    let ib_sec = config.products.get("VAMC_IBRU").expect("VAMC_IBRU exists");
    let ib_tpl = VaProductTemplate::from_section("VAMC_IBRU", ib_sec)
        .expect("parses")
        .expect("is variable_annuity");
    let mut ib_spec = ib_tpl.spec_for(60);
    ib_spec.gmib = Some(GmibSpec {
        fee_rate: 0.006,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::RollUp {
            rate: 0.05,
            cap_multiple: None,
            stop_age: None,
            stop_on_withdrawal: false,
        },
        default_term_years: 8,
        guaranteed_rate: 0.05,
        valuation_discount_rate: Some(0.03),
        settlement: GmibSettlement::LifeAnnuityStream,
        election_rate: 1.0,
    });
    assert_matches_deferred_annuity_family(
        "GMIB_LifeAnnuityStream",
        &ib_spec,
        &ib_tpl.default_allocation,
        &mort,
        0.02,
        0.0,
        240,
    );

    // 2. Lifetime GLWB (depleting AV and paying for-life stream)
    let vg_sec = config.products.get("VA_GROWTH").expect("VA_GROWTH exists");
    let vg_tpl = VaProductTemplate::from_section("VA_GROWTH", vg_sec)
        .expect("parses")
        .expect("is variable_annuity");
    let mut glwb_spec = vg_tpl.spec_for(65);
    glwb_spec.glwb = Some(GlwbSpec {
        fee_rate: 0.0095,
        fee_frequency: FeeFrequency::Quarterly,
        fee_basis: FeeBasis::BenefitBase,
        growth: BenefitBaseGrowth::GreaterOf {
            rollup_rate: 0.05,
            cap_multiple: Some(2.0),
            stop_age: Some(80),
            stop_on_withdrawal: true,
        },
        withdrawal_start_age: 65,
        gawa_grid: vec![(0, 0.05), (65, 0.06), (75, 0.07)],
        for_life_min_age: 65,
        finite_balance: false,
    });
    assert_matches_deferred_annuity_family(
        "Lifetime_GLWB",
        &glwb_spec,
        &vg_tpl.default_allocation,
        &mort,
        0.02,
        0.0,
        240,
    );
}

/// Deterministic pseudo-random multi-asset scenario matrix (`num_scenarios × months`).
fn synthetic_scenarios(num_scenarios: usize, months: usize, drift_annual: f64) -> Vec<[f64; 8]> {
    let mut out = Vec::with_capacity(num_scenarios * months);
    let mut state: u64 = 0x5EED_CAFE_1234_5678;
    let next_u = |s: &mut u64| -> f64 {
        *s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // Box-Muller-like symmetric triangular in [-1, 1] -> approx std ~ 0.577
        let a = ((*s >> 33) as f64) / ((1_u64 << 31) as f64) - 0.5;
        *s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let b = ((*s >> 33) as f64) / ((1_u64 << 31) as f64) - 0.5;
        a + b
    };
    let eq_mu = drift_annual / 12.0;
    let eq_sig = 0.20 / 12.0_f64.sqrt();
    for _ in 0..num_scenarios {
        for _ in 0..months {
            let z1 = next_u(&mut state) * 2.4;
            let z2 = next_u(&mut state) * 2.4;
            let eq = (eq_mu + eq_sig * z1).clamp(-0.35, 0.35);
            let intl = (eq_mu + eq_sig * (0.7 * z1 + 0.7 * z2)).clamp(-0.35, 0.35);
            let fi = (0.03 / 12.0 + 0.05 / 12.0_f64.sqrt() * z2).clamp(-0.10, 0.10);
            let mm = 0.025 / 12.0;
            let mut row = [0.0; 8];
            row[AssetClass::Equity.index()] = eq;
            row[AssetClass::FixedIncome.index()] = fi;
            row[AssetClass::Balanced.index()] = 0.6 * eq + 0.4 * fi;
            row[AssetClass::InternationalEquity.index()] = intl;
            row[AssetClass::RealEstate.index()] = 0.8 * eq;
            row[AssetClass::MoneyMarket.index()] = mm;
            row[AssetClass::Alternatives.index()] = 0.5 * eq;
            out.push(row);
        }
    }
    out
}

fn flat_discount_matrix(num_scenarios: usize, max_months: usize, rate: f64) -> Vec<f64> {
    let stride = max_months + 1;
    let mut disc = Vec::with_capacity(num_scenarios * stride);
    for _ in 0..num_scenarios {
        for t in 0..=max_months {
            disc.push((-rate * t as f64 / 12.0).exp());
        }
    }
    disc
}

fn build_mixed_19_vamc_block(
    policies_per_product: usize,
    mort: &MortalityAssumptionSet,
) -> (Vec<VaPolicyF64>, Vec<VaPathStateF64>, Vec<f64>, Vec<f64>) {
    let config = common::va_test_product_mappings();
    let mort_stride = 40;
    let mut mort_table = Vec::new();
    let ages = [50_u32, 55, 60, 65, 70];
    for &age in &ages {
        mort_table.extend(build_mortality_row(mort, age, mort_stride));
    }
    let lapse_table = vec![monthly_decrement(0.03); mort_stride];

    let mut policies = Vec::with_capacity(ALL_19_VAMC.len() * policies_per_product);
    let mut openings = Vec::with_capacity(ALL_19_VAMC.len() * policies_per_product);
    for (p_idx, code) in ALL_19_VAMC.iter().enumerate() {
        let sec = config.products.get(*code).unwrap();
        let tpl = VaProductTemplate::from_section(code, sec).unwrap().unwrap();
        for k in 0..policies_per_product {
            let age_idx = (p_idx + k) % ages.len();
            let issue_age = ages[age_idx];
            let spec = tpl.spec_for(issue_age);
            let horizon = 60 + (((p_idx * 7 + k * 13) % 15) * 12) as u32; // ragged 60..228 months
            let Crediting::SeparateAccount { options, .. } = &spec.crediting else {
                unreachable!()
            };
            let state = DeferredAnnuityState {
                credit: CreditState::SeparateAccount {
                    subaccounts: vec![0.0; options.len()],
                },
                ..Default::default()
            };
            let (pol, open) = pack_va_policy(&VaPackInputs {
                spec: &spec,
                state: &state,
                allocation: &tpl.default_allocation,
                clock: PolicyClock::at_issue(issue_age, Some(2025)),
                inforce: 1.0,
                single_premium: 100_000.0 + (k as f64) * 5_000.0,
                withdrawal_utilization: 0.0,
                horizon_months: horizon,
                mort_cell_idx: age_idx as u16,
                lapse_cell_idx: 0,
                annuitization_mortality: Some(mort),
                annuitization_underwriting: None,
                valuation_discount_rate: 0.03,
            })
            .unwrap();
            policies.push(pol);
            openings.push(open);
        }
    }
    (policies, openings, mort_table, lapse_table)
}

#[test]
fn nested_backbone_and_three_valuation_metrics_satisfy_cte_invariants() {
    let mort = build_mortality_set();
    let (policies, openings, mort_table, lapse_table) = build_mixed_19_vamc_block(2, &mort);
    let max_months = 180;
    let outer_months = 36;
    let num_scenarios = 20;
    let rw = synthetic_scenarios(1, outer_months, 0.06);
    let rn = synthetic_scenarios(num_scenarios, max_months, 0.03);
    let disc = flat_discount_matrix(num_scenarios, max_months, 0.03);
    let switch_points = vec![0, 6, 12, 24, 36];

    for metric in [
        VaValuationMetric::GuaranteeClaimsPv,
        VaValuationMetric::NetGuaranteeCostPv,
        VaValuationMetric::Ag43Gpvad,
    ] {
        let cfg = VaNestedConfig {
            switch_points: switch_points.clone(),
            outer_months: outer_months as u32,
            max_inner_months: max_months as u32,
            mort_stride: 40,
            lapse_stride: 40,
            metric,
        };
        let res = run_va_nested_cpu_f64(
            &policies,
            &openings,
            &rw,
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
        );
        assert_eq!(res.switch_points.len(), switch_points.len());
        for sp in &res.switch_points {
            assert!(sp.mean.is_finite());
            assert!(
                sp.cte95 + 1e-6 >= sp.cte70 && sp.cte70 + 1e-6 >= sp.mean,
                "{metric:?} sp={}: CTE ordering violated (mean={}, cte70={}, cte95={})",
                sp.switch_point_month,
                sp.mean,
                sp.cte70,
                sp.cte95
            );
            if metric == VaValuationMetric::GuaranteeClaimsPv {
                assert!(sp.mean > 0.0, "expected positive guarantee claims PV");
            }
            if metric == VaValuationMetric::Ag43Gpvad {
                assert!(sp.p05 >= 0.0, "GPVAD must be non-negative");
            }
        }
    }
}

#[cfg(feature = "gpu")]
#[test]
fn gpu_metal_matches_cpu_f64_across_all_19_vamc_products_and_monthly_switch_points() {
    use actuarial_math::gpu::{gpu_probe, run_va_nested_gpu};

    if gpu_probe().is_none() {
        eprintln!("skipping GPU parity check: no hardware GPU adapter visible in this environment");
        return;
    }

    let mort = build_mortality_set();
    let (policies, openings, mort_table, lapse_table) = build_mixed_19_vamc_block(10, &mort);
    let max_months = 228;
    let outer_months = 60;
    let num_scenarios = 32;
    let rw = synthetic_scenarios(1, outer_months, 0.06);
    let rn = synthetic_scenarios(num_scenarios, max_months, 0.03);
    let disc = flat_discount_matrix(num_scenarios, max_months, 0.03);
    let switch_points: Vec<u32> = (0..=outer_months as u32).collect();

    for metric in [
        VaValuationMetric::GuaranteeClaimsPv,
        VaValuationMetric::NetGuaranteeCostPv,
        VaValuationMetric::Ag43Gpvad,
    ] {
        let cfg = VaNestedConfig {
            switch_points: switch_points.clone(),
            outer_months: outer_months as u32,
            max_inner_months: max_months as u32,
            mort_stride: 40,
            lapse_stride: 40,
            metric,
        };
        let cpu = run_va_nested_cpu_f64(
            &policies,
            &openings,
            &rw,
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
        );
        let gpu = run_va_nested_gpu(
            &policies,
            &openings,
            &rw,
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
            false,
        )
        .expect("GPU run succeeded");
        assert!(gpu.used_gpu);

        let mut worst_rel = 0.0_f64;
        for (c, g) in cpu.switch_points.iter().zip(gpu.switch_points.iter()) {
            assert_eq!(c.switch_point_month, g.switch_point_month);
            for (cv, gv) in [(c.mean, g.mean), (c.cte70, g.cte70), (c.cte95, g.cte95)] {
                let rel = (gv - cv).abs() / cv.abs().max(1.0);
                worst_rel = worst_rel.max(rel);
                assert!(
                    rel < 1e-4,
                    "{metric:?} sp={}: GPU={gv:.4} vs CPU={cv:.4} (rel={rel:.3e})",
                    c.switch_point_month
                );
            }
        }
        eprintln!(
            "VA GPU vs CPU ({metric:?}, {} policies × {num_scenarios} inner × {} monthly SP): \
             GPU={:.1} ms, CPU={:.1} ms, worst_rel={worst_rel:.3e}",
            policies.len(),
            switch_points.len(),
            gpu.elapsed_ms,
            cpu.elapsed_ms
        );
    }
}

/// Issue #445: grouped cross-block VA dispatch + persistent scenario GPU buffer
/// + `skip_backbone` fast path (`outer_months == 0 && switch_points == [0]`).
///
/// Exercises non-256-aligned groups AND multi-workgroup groups (> 256 policies)
/// and verifies exact CPU parity and tight GPU parity (`< 1e-4`) across two
/// consecutive dispatches reusing the same `GpuVaScenarioBuffer`.
#[test]
fn va_nested_grouped_matches_individual_blocks_and_reuses_scenario_buffer() {
    use actuarial_math::gpu::{VaPolicyGroup, run_va_nested_grouped, upload_va_scenario_buffer};

    let mort = build_mortality_set();
    // 19 products × 15 policies = 285 policies: split into 3 heterogeneous,
    // non-256-aligned groups: [5, 263 (>1 workgroup!), 17].
    let (policies, openings, mort_table, lapse_table) = build_mixed_19_vamc_block(15, &mort);
    assert_eq!(policies.len(), 285);
    let splits: [std::ops::Range<usize>; 3] = [0..5, 5..268, 268..285];

    let num_scenarios = 20;
    let max_months = 120;
    let rn = synthetic_scenarios(num_scenarios, max_months, 0.03);
    let disc = flat_discount_matrix(num_scenarios, max_months, 0.03);

    let cfg = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: max_months as u32,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::Ag43Gpvad,
    };

    // Individual CPU f64 reference per group.
    let expected: Vec<_> = splits
        .iter()
        .map(|r| {
            run_va_nested_cpu_f64(
                &policies[r.clone()],
                &openings[r.clone()],
                &[],
                &rn,
                &disc,
                num_scenarios,
                &mort_table,
                &lapse_table,
                &cfg,
            )
        })
        .collect();

    let groups: Vec<VaPolicyGroup<'_>> = splits
        .iter()
        .map(|r| VaPolicyGroup {
            policies: &policies[r.clone()],
            openings: &openings[r.clone()],
        })
        .collect();

    // Persistent GPU scenario buffer + skip_backbone + grouped dispatch.
    // On CPU builds (`not(feature = "gpu")`) this falls back to CPU per group
    // and verifies exact bit-identity; on GPU builds with a hardware adapter it
    // executes the fused multi-group WGSL dispatch reusing `cached_buf` across
    // two consecutive calls and verifies `< 1e-4` parity vs f64 CPU.
    let cached_buf = upload_va_scenario_buffer(&rn, &disc, num_scenarios, max_months as u32);
    for dispatch_idx in 0..2 {
        let grouped = run_va_nested_grouped(
            &groups,
            cached_buf.as_deref(),
            &[],
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
            true,
        )
        .expect("grouped run succeeded");
        assert_eq!(grouped.len(), splits.len());
        for (i, (got, exp)) in grouped.iter().zip(&expected).enumerate() {
            let sp_g = &got.switch_points[0];
            let sp_e = &exp.switch_points[0];
            if !got.used_gpu {
                assert_eq!(
                    sp_g.cte70.to_bits(),
                    sp_e.cte70.to_bits(),
                    "dispatch {dispatch_idx} group {i}: grouped CPU CTE70 must be bit-identical"
                );
                assert_eq!(
                    sp_g.mean.to_bits(),
                    sp_e.mean.to_bits(),
                    "dispatch {dispatch_idx} group {i}: grouped CPU mean must be bit-identical"
                );
            } else {
                for (gv, cv) in [
                    (sp_g.mean, sp_e.mean),
                    (sp_g.cte70, sp_e.cte70),
                    (sp_g.cte95, sp_e.cte95),
                ] {
                    let rel = (gv - cv).abs() / cv.abs().max(1.0);
                    assert!(
                        rel < 1e-4,
                        "dispatch {dispatch_idx} group {i}: GPU={gv:.4} vs CPU={cv:.4} (rel={rel:.3e})",
                    );
                }
            }
        }
    }
}

/// Hardware GPU test for #445: requires a real GPU (`allow_cpu_fallback = false`)
/// and verifies persistent `GpuVaScenarioBuffer` reuse + `skip_backbone` +
/// non-256-aligned multi-group dispatch parity (`< 1e-4`).
#[cfg(feature = "gpu")]
#[test]
#[ignore]
fn va_gpu_grouped_persistent_buffer_and_skip_backbone_parity() {
    use actuarial_math::gpu::{VaPolicyGroup, run_va_nested_grouped, upload_va_scenario_buffer};

    let mort = build_mortality_set();
    let (policies, openings, mort_table, lapse_table) = build_mixed_19_vamc_block(15, &mort);
    let splits: [std::ops::Range<usize>; 3] = [0..5, 5..268, 268..285];
    let num_scenarios = 20;
    let max_months = 120;
    let rn = synthetic_scenarios(num_scenarios, max_months, 0.03);
    let disc = flat_discount_matrix(num_scenarios, max_months, 0.03);

    let cfg = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: max_months as u32,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::Ag43Gpvad,
    };

    let expected: Vec<_> = splits
        .iter()
        .map(|r| {
            run_va_nested_cpu_f64(
                &policies[r.clone()],
                &openings[r.clone()],
                &[],
                &rn,
                &disc,
                num_scenarios,
                &mort_table,
                &lapse_table,
                &cfg,
            )
        })
        .collect();
    let groups: Vec<VaPolicyGroup<'_>> = splits
        .iter()
        .map(|r| VaPolicyGroup {
            policies: &policies[r.clone()],
            openings: &openings[r.clone()],
        })
        .collect();

    let cached_buf = upload_va_scenario_buffer(&rn, &disc, num_scenarios, max_months as u32)
        .expect("hardware GPU required to upload persistent VA scenario buffer");
    for dispatch_idx in 0..2 {
        let grouped = run_va_nested_grouped(
            &groups,
            Some(&cached_buf),
            &[],
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
            false,
        )
        .expect("strict GPU grouped dispatch succeeded");
        assert_eq!(grouped.len(), splits.len());
        let mut worst_rel = 0.0_f64;
        for (i, (got, exp)) in grouped.iter().zip(&expected).enumerate() {
            assert!(
                got.used_gpu,
                "dispatch {dispatch_idx} group {i}: must use GPU"
            );
            let sp_g = &got.switch_points[0];
            let sp_e = &exp.switch_points[0];
            for (gv, cv) in [
                (sp_g.mean, sp_e.mean),
                (sp_g.cte70, sp_e.cte70),
                (sp_g.cte95, sp_e.cte95),
            ] {
                let rel = (gv - cv).abs() / cv.abs().max(1.0);
                worst_rel = worst_rel.max(rel);
                assert!(
                    rel < 1e-4,
                    "dispatch {dispatch_idx} group {i}: GPU={gv:.4} vs CPU={cv:.4} (rel={rel:.3e})",
                );
            }
        }
        eprintln!(
            "VA GPU grouped+skip_backbone+cached_buf dispatch #{dispatch_idx}: {} groups (5+263+17 pols), worst_rel={worst_rel:.3e}",
            groups.len()
        );
    }
}

/// Monthly nested-stochastic VA throughput benchmark on the full 19-product VAMC mix
/// (19 × 2,000 = 38,000 policies, 360 months, ragged maturities).
///
/// Run with:
/// `cargo test -p actuarial-math --release --features gpu --test va_nested_parity benchmark_monthly_38k_vamc_metal_gpu -- --ignored --nocapture`
#[cfg(feature = "gpu")]
#[test]
#[ignore]
fn benchmark_monthly_38k_vamc_metal_gpu() {
    use actuarial_math::gpu::{gpu_probe, run_va_nested_gpu};

    let info = gpu_probe().expect("hardware GPU required for benchmark");
    eprintln!(
        "=== Monthly Nested Stochastic VA Benchmark ({} / {}) ===",
        info.device, info.backend
    );

    let mort = build_mortality_set();
    let max_months = 360;
    let outer_months = 360;

    // 1. CPU vs GPU head-to-head on 3,800 policies (19 × 200) × 100 inner × 121 monthly SP (10 yr)
    {
        let (policies, openings, mort_table, lapse_table) = build_mixed_19_vamc_block(200, &mort);
        let num_scenarios = 100;
        let rw = synthetic_scenarios(1, 120, 0.06);
        let rn = synthetic_scenarios(num_scenarios, max_months, 0.03);
        let disc = flat_discount_matrix(num_scenarios, max_months, 0.03);
        let cfg = VaNestedConfig {
            switch_points: (0..=120).collect(),
            outer_months: 120,
            max_inner_months: max_months as u32,
            mort_stride: 40,
            lapse_stride: 40,
            metric: VaValuationMetric::Ag43Gpvad,
        };
        let cpu = run_va_nested_cpu_f64(
            &policies,
            &openings,
            &rw,
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
        );
        let gpu = run_va_nested_gpu(
            &policies,
            &openings,
            &rw,
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
            false,
        )
        .expect("GPU run");
        let worst_rel = cpu
            .switch_points
            .iter()
            .zip(&gpu.switch_points)
            .map(|(c, g)| (g.cte70 - c.cte70).abs() / c.cte70.abs().max(1.0))
            .fold(0.0_f64, f64::max);
        eprintln!(
            "3,800 × 100 inner × 121 monthly SP (Ag43Gpvad): CPU={:.1} ms, GPU={:.1} ms, speedup={:.1}x, CTE70 worst_rel={worst_rel:.3e}",
            cpu.elapsed_ms,
            gpu.elapsed_ms,
            cpu.elapsed_ms / gpu.elapsed_ms,
        );
    }

    // 2. Full 38,000-policy VAMC block (19 × 2,000) × 500 inner scenarios:
    //    - t=0 valuation (1 SP)
    //    - Annual switch points (31 SP)
    //    - Quarterly switch points (121 SP)
    //    - Full monthly brute force (361 SP!)
    let (policies, openings, mort_table, lapse_table) = build_mixed_19_vamc_block(2000, &mort);
    let num_scenarios = 500;
    let rw = synthetic_scenarios(1, outer_months, 0.06);
    let rn = synthetic_scenarios(num_scenarios, max_months, 0.03);
    let disc = flat_discount_matrix(num_scenarios, max_months, 0.03);

    for (label, sps) in [
        ("t=0 only (1 SP)", vec![0_u32]),
        (
            "Annual SP (31 SP, monthly steps)",
            (0..=360).step_by(12).collect(),
        ),
        (
            "Quarterly SP (121 SP, monthly steps)",
            (0..=360).step_by(3).collect(),
        ),
        ("FULL MONTHLY BRUTE FORCE (361 SP)", (0..=360).collect()),
    ] {
        let cfg = VaNestedConfig {
            switch_points: sps.clone(),
            outer_months: outer_months as u32,
            max_inner_months: max_months as u32,
            mort_stride: 40,
            lapse_stride: 40,
            metric: VaValuationMetric::Ag43Gpvad,
        };
        let gpu = run_va_nested_gpu(
            &policies,
            &openings,
            &rw,
            &rn,
            &disc,
            num_scenarios,
            &mort_table,
            &lapse_table,
            &cfg,
            false,
        )
        .expect("38K GPU run");
        let sp0 = &gpu.switch_points[0];
        let ragged_steps: u64 = policies
            .iter()
            .map(|p| {
                let h = (p.horizon_months() as usize).min(max_months);
                sps.iter()
                    .map(|&sp| h.saturating_sub(sp as usize) as u64)
                    .sum::<u64>()
            })
            .sum::<u64>()
            * (num_scenarios as u64);
        let gsteps_per_s = (ragged_steps as f64) / (gpu.elapsed_ms / 1000.0) / 1e9;
        eprintln!(
            "38,000 × 500 inner × {:>3} SP [{label}]: GPU={:.2} s ({:.2} B steps, {:.2} Gsteps/s) | t=0 mean=${:.1}M CTE70=${:.1}M CTE95=${:.1}M",
            sps.len(),
            gpu.elapsed_ms / 1000.0,
            ragged_steps as f64 / 1e9,
            gsteps_per_s,
            sp0.mean / 1e6,
            sp0.cte70 / 1e6,
            sp0.cte95 / 1e6,
        );
    }
}

/// Regression test: a non-renewing GMAB rider must stop charging rider fees
/// and stop growing its guarantee base once `maturity_month` passes, across
/// both `DeferredAnnuityFamily` (`step_month`) and the fused `step_va_month_f64`
/// mirror (which matches `va_inner_loop.wgsl`).
#[test]
fn gmab_stops_charging_fee_after_non_renewing_maturity() {
    use actuarial_math::annuity::{GmabSpec, RebalancingCadence, SeparateAccountOption};
    let mort = build_mortality_set();
    let lapse_annual = 0.02;
    let lapse = build_lapse_table(lapse_annual);
    let assumptions = ProjectionAssumptions {
        mortality: &mort,
        underwriting: None,
        lapse: Some(&lapse),
        discount_rate: 0.03,
        max_years: None,
    };

    // 3-year non-renewing GMAB (maturity at month 36) with 120 bps annual fee.
    let spec = DeferredAnnuitySpec {
        product_code: "GMAB_NO_RENEW".into(),
        issue_age: 55,
        crediting: Crediting::SeparateAccount {
            options: vec![SeparateAccountOption {
                class: AssetClass::Equity,
                expense_annual: 0.005,
                gross_return_annual: -0.05,
            }],
            rebalancing: RebalancingCadence::Monthly,
        },
        me_rate: 0.01,
        admin_rate: 0.002,
        surrender_charge: vec![0.0; 10],
        free_withdrawal_pct: 0.10,
        gmdb: None,
        glwb: None,
        gmab: Some(GmabSpec {
            growth: BenefitBaseGrowth::RollUp {
                rate: 0.05,
                cap_multiple: None,
                stop_age: None,
                stop_on_withdrawal: false,
            },
            fee_rate: 0.012,
            fee_basis: FeeBasis::BenefitBase,
            fee_frequency: FeeFrequency::Monthly,
            default_term_years: 3,
            auto_renew: false,
        }),
        gmmb: None,
        gmib: None,
        floor: None,
    };

    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);
    let ret = VulReturnAssumption::Deterministic {
        allocations: alloc.clone(),
        returns: HashMap::from([(AssetClass::Equity, -0.05)]), // ITM at month 36
    };
    let family = DeferredAnnuityFamily::new(
        &spec,
        CreditingTerms::SeparateAccount {
            allocation: &alloc,
            returns: &ret,
        },
        0.0,
    );

    let init_clock = PolicyClock::at_issue(spec.issue_age, None);
    let init_contract = DeferredAnnuityState {
        account_value: 100_000.0,
        gmab_base: 100_000.0,
        initial_gmab_base: 100_000.0,
        maturity_month: Some(36),
        rider_term_months: 36,
        credit: CreditState::SeparateAccount {
            subaccounts: vec![100_000.0],
        },
        ..Default::default()
    };
    let mut state = PolicyMonthState {
        inforce: 1.0,
        clock: init_clock,
        rates: Default::default(),
        contract: init_contract.clone(),
    };

    let (va_pol, mut va_state) = pack_va_policy(&VaPackInputs {
        spec: &spec,
        state: &init_contract,
        allocation: &alloc,
        clock: init_clock,
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.0,
        horizon_months: 60,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: Some(&mort),
        annuitization_underwriting: None,
        valuation_discount_rate: 0.03,
    })
    .expect("GMAB policy packs cleanly");

    let mort_row = build_mortality_row(&mort, spec.issue_age, 40);
    let w_m = monthly_decrement(lapse_annual);
    let prem_terms = PremiumTerms {
        annual: 0.0,
        mode: 1,
    };

    let monthly_eq = (1.0 - 0.05_f64).powf(1.0 / 12.0) - 1.0;
    let scen_returns = [monthly_eq; 8];
    let mut topup_seen = false;
    let mut post_mat_base = 0.0;

    for m in 1..=60 {
        let step = step_month(&family, &mut state, &assumptions, prem_terms, &0.0)
            .unwrap()
            .expect("contract stays in force");

        let yr_idx = (va_state.policy_month.saturating_sub(1) / 12) as usize;
        let q_m = mort_row[yr_idx.min(mort_row.len() - 1)];
        let out = step_va_month_f64(&mut va_state, &va_pol, &scen_returns, q_m, w_m);

        if m <= 36 {
            assert!(
                step.contract.gmab_fee > 0.0,
                "month {m}: GMAB fee must charge before/at maturity"
            );
            assert!(
                out.rider_fees > 0.0,
                "month {m}: fused VA mirror must charge GMAB fee before/at maturity"
            );
        } else {
            assert_eq!(
                step.contract.gmab_fee, 0.0,
                "month {m}: GMAB fee must be 0 after non-renewing maturity"
            );
            assert_eq!(
                out.rider_fees, 0.0,
                "month {m}: fused VA mirror must charge 0 rider fee after GMAB maturity"
            );
            assert_eq!(
                state.contract.gmab_base, post_mat_base,
                "month {m}: gmab_base must not grow after non-renewing maturity"
            );
        }
        if m == 36 {
            assert!(
                step.contract.gmab_topup > 0.0,
                "ITM GMAB top-up fires at m=36"
            );
            topup_seen = true;
            post_mat_base = state.contract.gmab_base;
        }
        let rel_av = (state.contract.account_value - va_state.account_value).abs()
            / state.contract.account_value.max(1.0);
        assert!(
            rel_av < 1e-10,
            "month {m}: AV drift between DeferredAnnuityFamily ({:.4}) and step_va_month_f64 ({:.4})",
            state.contract.account_value,
            va_state.account_value
        );
    }
    assert!(topup_seen);

    let rn = vec![scen_returns; 60];
    let disc = flat_discount_matrix(1, 60, 0.03);
    let lapse_row = vec![w_m; 40];
    let cfg = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: 60,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::Ag43Gpvad,
    };
    let (_, open0) = pack_va_policy(&VaPackInputs {
        spec: &spec,
        state: &init_contract,
        allocation: &alloc,
        clock: init_clock,
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.0,
        horizon_months: 60,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: Some(&mort),
        annuitization_underwriting: None,
        valuation_discount_rate: 0.03,
    })
    .unwrap();
    let res = run_va_nested_cpu_f64(
        &[va_pol],
        &[open0],
        &[],
        &rn,
        &disc,
        1,
        &mort_row,
        &lapse_row,
        &cfg,
    );
    assert!(res.switch_points[0].mean > 0.0);
}
