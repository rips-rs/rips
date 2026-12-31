//! Fused monthly nested-stochastic Variable Annuity (AG 43 / VM-21) engine
//! (`spec/va-nested-stochastic`, `KernelId::VariableAnnuity`).
//!
//! Covers all 19 VAMC VA rider types (`GMDB`, finite-balance `GMWB`, lifetime
//! `GLWB`, `GMAB`, floored `GMMB`, `GMIB` `LumpSumPv` & `LifeAnnuityStream`),
//! all 4 `BenefitBaseGrowth` rules (`ReturnOfPremium`, `RollUp`, `StepUp`,
//! `GreaterOf`), all 7 `AssetClass`es with per-class expenses and rebalancing
//! cadences, and production monthly mechanics (`/12` charges, compound monthly
//! mortality/lapse `1 - (1 - r)^(1/12)`).
//!
//! Architecture:
//! - Walk each policy along the outer real-world return path once, snapshotting
//!   its compact [`VaPathState`] (`80` bytes) at every requested switch point.
//! - Each `(policy, inner_scenario)` continuation restarts from its snapshot
//!   and runs only to that policy's own horizon/maturity (`ragged` termination).
//! - Produces the full `num_switch_points × num_inner_scenarios` PV matrix in
//!   `f64`, enabling exact AG 43 / VM-21 **CTE70**, **CTE95**, mean, and
//!   percentile profiles at every monthly switch point `0..=horizon`.

use std::collections::HashMap;

use rayon::prelude::*;

use crate::annuity::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GmibSettlement,
    RebalancingCadence,
};
use crate::mortality::{MortalityAssumptionSet, UnderwritingAdjustments};
use crate::policy_month::PolicyClock;
use crate::policy_month::deferred_annuity::{DeferredAnnuityState, life_annuity_factor};
use crate::scenario::AssetClass;

use super::generated_va_kernel::{lookup_va_table_f64, va_state_is_live_f64};

/// Workgroup size for `va_inner_sp` (256 threads per workgroup, tree-reduced
/// in workgroup shared memory).
pub const VA_WORKGROUP_SIZE: u32 = super::aggregate::WORKGROUP_SIZE;

/// Depletion threshold sourced directly from `deferred_annuity::AV_DEPLETION_THRESHOLD`.
pub const VA_AV_DEPLETION_THRESHOLD: f64 =
    crate::policy_month::deferred_annuity::AV_DEPLETION_THRESHOLD;

/// Packed state flag bits in `VaPathState::meta[3]`.
pub const FLAG_HAS_WITHDRAWN: u32 = 1 << 0;
pub const FLAG_DEPLETED: u32 = 1 << 1;
pub const FLAG_ANNUITIZED: u32 = 1 << 2;
pub const FLAG_RETIRED: u32 = 1 << 3;
pub const FLAG_ANNUITIZATION_MONTH_SHIFT: u32 = 16;

/// Valuation PV metric accumulated along each inner path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum VaValuationMetric {
    /// Gross discounted insurer guarantee claims (`GMDB` excess + `GMWB/GLWB`
    /// shortfall + `GMAB` top-up + `GMMB` maturity excess + `GMIB` payout).
    /// Direct analogue of VAMC `Pricer*` and JuliaActuary guarantee PV.
    #[default]
    GuaranteeClaimsPv = 0,
    /// Net guarantee cost PV: insurer guarantee claims minus rider fees.
    NetGuaranteeCostPv = 1,
    /// AG 43 / VM-21 Greatest Present Value of Accumulated Deficiencies (GPVAD):
    /// `max_{t >= sp} PV_sp(cumulative net insurer cash outflow through t)` where
    /// net outflow = guarantee claims − contract & rider fees.
    Ag43Gpvad = 2,
}

/// Living-benefit rider kind packed into `VaGpuPolicy::cfg0[0]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum VaLivingBenefitKind {
    #[default]
    None = 0,
    FiniteGmwb = 1,
    LifetimeGlwb = 2,
    Gmab = 3,
    Gmmb = 4,
    GmibLumpSum = 5,
    GmibLifeAnnuity = 6,
}

impl VaLivingBenefitKind {
    #[inline]
    pub const fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::FiniteGmwb,
            2 => Self::LifetimeGlwb,
            3 => Self::Gmab,
            4 => Self::Gmmb,
            5 => Self::GmibLumpSum,
            6 => Self::GmibLifeAnnuity,
            _ => Self::None,
        }
    }
}

pub use super::generated_schema::{VaGpuPolicy, VaPathState, VaUniformParams};

/// Full-precision `f64` mirror of [`VaPathState`] for CPU ground truth.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VaPathStateF64 {
    pub sa: [f64; 8],
    pub account_value: f64,
    pub gmdb_base: f64,
    pub lb_base: f64,
    /// Remaining finite-balance GMWB pool (`FiniteGmwb`) or `gawa` (`LifetimeGlwb`).
    pub gmwb_balance_or_gawa: f64,
    pub free_wd_base: f64,
    pub free_wd_remaining: f64,
    /// Remaining annual `gawa` (`LifetimeGlwb`) or `annual_annuity_payment` (`GmibLifeAnnuity`).
    pub gawa_rem_or_annuity_pay: f64,
    pub inforce: f64,
    pub policy_month: u32,
    pub attained_age_months: u32,
    pub maturity_month: u32,
    pub flags: u32,
}

impl VaPathStateF64 {
    /// Convert to compact `f32` GPU layout.
    pub fn to_gpu(&self) -> VaPathState {
        VaPathState {
            sa0: [
                self.sa[0] as f32,
                self.sa[1] as f32,
                self.sa[2] as f32,
                self.sa[3] as f32,
            ],
            sa1: [self.sa[4] as f32, self.sa[5] as f32, self.sa[6] as f32, 0.0],
            v0: [
                self.account_value as f32,
                self.gmdb_base as f32,
                self.lb_base as f32,
                self.gmwb_balance_or_gawa as f32,
            ],
            v1: [
                self.free_wd_base as f32,
                self.free_wd_remaining as f32,
                self.gawa_rem_or_annuity_pay as f32,
                self.inforce as f32,
            ],
            meta: [
                self.policy_month,
                self.attained_age_months,
                self.maturity_month,
                self.flags,
            ],
        }
    }

    /// Widen from `f32` GPU layout.
    pub fn from_gpu(s: &VaPathState) -> Self {
        Self {
            sa: [
                f64::from(s.sa0[0]),
                f64::from(s.sa0[1]),
                f64::from(s.sa0[2]),
                f64::from(s.sa0[3]),
                f64::from(s.sa1[0]),
                f64::from(s.sa1[1]),
                f64::from(s.sa1[2]),
                0.0,
            ],
            account_value: f64::from(s.v0[0]),
            gmdb_base: f64::from(s.v0[1]),
            lb_base: f64::from(s.v0[2]),
            gmwb_balance_or_gawa: f64::from(s.v0[3]),
            free_wd_base: f64::from(s.v1[0]),
            free_wd_remaining: f64::from(s.v1[1]),
            gawa_rem_or_annuity_pay: f64::from(s.v1[2]),
            inforce: f64::from(s.v1[3]),
            policy_month: s.meta[0],
            attained_age_months: s.meta[1],
            maturity_month: s.meta[2],
            flags: s.meta[3],
        }
    }
}

/// Full-precision `f64` mirror of [`VaGpuPolicy`] for exact CPU parity.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VaPolicyF64 {
    pub alloc: [f64; 8],
    pub exp_factor: [f64; 8],
    pub me_plus_admin_monthly: f64,
    pub free_withdrawal_pct: f64,
    pub withdrawal_utilization: f64,
    pub initial_gmdb_base: f64,
    pub initial_lb_base: f64,
    pub gmdb_fee_rate: f64,
    pub gmdb_rollup_rate: f64,
    pub gmdb_cap_multiple: f64,
    pub lb_fee_rate: f64,
    pub lb_rollup_rate: f64,
    pub lb_cap_multiple: f64,
    pub wb_rate_or_gmib_rg: f64,
    pub gmib_pv_factor: f64,
    pub single_premium: f64,
    pub gawa_pct_initial: f64,
    /// Flat per-policy monthly company maintenance expense (scaled by `bom` inforce; B5).
    pub maintenance_expense_monthly: f64,
    pub sc: [f64; 8],
    pub cfg0: [u32; 4],
}

impl VaPolicyF64 {
    /// Convert to compact `f32` GPU layout.
    pub fn to_gpu(&self) -> VaGpuPolicy {
        VaGpuPolicy {
            alloc0: [
                self.alloc[0] as f32,
                self.alloc[1] as f32,
                self.alloc[2] as f32,
                self.alloc[3] as f32,
            ],
            alloc1: [
                self.alloc[4] as f32,
                self.alloc[5] as f32,
                self.alloc[6] as f32,
                0.0,
            ],
            exp_factor0: [
                self.exp_factor[0] as f32,
                self.exp_factor[1] as f32,
                self.exp_factor[2] as f32,
                self.exp_factor[3] as f32,
            ],
            exp_factor1: [
                self.exp_factor[4] as f32,
                self.exp_factor[5] as f32,
                self.exp_factor[6] as f32,
                1.0,
            ],
            contract0: [
                self.me_plus_admin_monthly as f32,
                self.free_withdrawal_pct as f32,
                self.withdrawal_utilization as f32,
                self.initial_gmdb_base as f32,
            ],
            contract1: [
                self.initial_lb_base as f32,
                self.gmdb_fee_rate as f32,
                self.gmdb_rollup_rate as f32,
                self.gmdb_cap_multiple as f32,
            ],
            lb0: [
                self.lb_fee_rate as f32,
                self.lb_rollup_rate as f32,
                self.lb_cap_multiple as f32,
                self.wb_rate_or_gmib_rg as f32,
            ],
            lb1: [
                self.gmib_pv_factor as f32,
                self.single_premium as f32,
                self.gawa_pct_initial as f32,
                self.maintenance_expense_monthly as f32,
            ],
            sc0: [
                self.sc[0] as f32,
                self.sc[1] as f32,
                self.sc[2] as f32,
                self.sc[3] as f32,
            ],
            sc1: [
                self.sc[4] as f32,
                self.sc[5] as f32,
                self.sc[6] as f32,
                self.sc[7] as f32,
            ],
            cfg0: self.cfg0,
        }
    }

    #[inline]
    pub const fn horizon_months(&self) -> u32 {
        (self.cfg0[2] >> 20) & 0xFFF
    }

    #[inline]
    pub const fn mort_cell_idx(&self) -> usize {
        (self.cfg0[3] & 0xFFFF) as usize
    }

    #[inline]
    pub const fn lapse_cell_idx(&self) -> usize {
        ((self.cfg0[3] >> 16) & 0xFFFF) as usize
    }

    /// Update packed mortality and lapse table cell indices (used when merging
    /// independently packed blocks into a shared cross-block GPU dispatch).
    #[inline]
    pub fn set_table_cells(&mut self, mort_idx: u16, lapse_idx: u16) {
        self.cfg0[3] = (mort_idx as u32) | ((lapse_idx as u32) << 16);
    }

    /// Attach a flat per-policy monthly company maintenance expense (B5).
    #[inline]
    pub fn with_maintenance_expense_monthly(mut self, monthly: f64) -> Self {
        self.maintenance_expense_monthly = monthly;
        self
    }
}

#[inline]
fn encode_freq(f: FeeFrequency) -> u32 {
    match f {
        FeeFrequency::Monthly => 0,
        FeeFrequency::Quarterly => 1,
        FeeFrequency::Annual => 2,
    }
}

#[inline]
fn encode_fee_basis(b: FeeBasis) -> u32 {
    match b {
        FeeBasis::BenefitBase => 0,
        FeeBasis::AccountValue => 1,
    }
}

#[inline]
fn encode_rebalancing(r: RebalancingCadence) -> u32 {
    match r {
        RebalancingCadence::Monthly => 0,
        RebalancingCadence::Quarterly => 1,
        RebalancingCadence::Annual => 2,
        RebalancingCadence::Never => 3,
    }
}

#[inline]
fn encode_growth(
    g: BenefitBaseGrowth,
    rate_override: Option<f64>,
) -> (u32, u32, u32, u32, f64, f64) {
    let eff_rate = |r: f64| rate_override.filter(|v| *v > 0.0).unwrap_or(r);
    match g {
        BenefitBaseGrowth::ReturnOfPremium => (0, 0, 0, 0, 0.0, 0.0),
        BenefitBaseGrowth::RollUp {
            rate,
            cap_multiple,
            stop_age,
            stop_on_withdrawal,
        } => (
            1,
            2,
            stop_age.unwrap_or(0),
            u32::from(stop_on_withdrawal),
            eff_rate(rate),
            cap_multiple.unwrap_or(0.0),
        ),
        BenefitBaseGrowth::StepUp {
            frequency,
            stop_age,
        } => (
            2,
            encode_freq(frequency),
            stop_age.unwrap_or(0),
            0,
            0.0,
            0.0,
        ),
        BenefitBaseGrowth::GreaterOf {
            rollup_rate,
            cap_multiple,
            stop_age,
            stop_on_withdrawal,
        } => (
            3,
            2,
            stop_age.unwrap_or(0),
            u32::from(stop_on_withdrawal),
            eff_rate(rollup_rate),
            cap_multiple.unwrap_or(0.0),
        ),
    }
}

pub use crate::interest::monthly_equivalent;
pub use crate::policy_month::conventions::monthly_decrement;

/// Inputs required to pack a [`DeferredAnnuitySpec`] + [`DeferredAnnuityState`]
/// into a fused [`VaPolicyF64`] + [`VaPathStateF64`].
pub struct VaPackInputs<'a> {
    pub spec: &'a DeferredAnnuitySpec,
    pub state: &'a DeferredAnnuityState,
    pub allocation: &'a HashMap<AssetClass, f64>,
    pub clock: PolicyClock,
    pub inforce: f64,
    pub single_premium: f64,
    pub withdrawal_utilization: f64,
    pub horizon_months: u32,
    pub mort_cell_idx: u16,
    pub lapse_cell_idx: u16,
    pub annuitization_mortality: Option<&'a MortalityAssumptionSet>,
    pub annuitization_underwriting: Option<&'a UnderwritingAdjustments>,
    pub valuation_discount_rate: f64,
}

/// Pack a production [`DeferredAnnuitySpec`] + [`DeferredAnnuityState`] into the
/// fused kernel's [`VaPolicyF64`] + [`VaPathStateF64`].
///
/// Supports every rider configuration across all 19 `VAMC_*` products,
/// `VA_GROWTH`, and `VA_US_S`. Returns `Err` only for non-separate-account
/// specs or unsupported dual-living-benefit combinations.
pub fn pack_va_policy(inputs: &VaPackInputs<'_>) -> Result<(VaPolicyF64, VaPathStateF64), String> {
    let spec = inputs.spec;
    let state = inputs.state;

    if let Some(reason) = spec.gpu_kernel_unsupported_reason() {
        return Err(format!("{}: {reason}", spec.product_code));
    }

    let Crediting::SeparateAccount {
        options,
        rebalancing,
    } = &spec.crediting
    else {
        return Err(format!(
            "{}: VA nested kernel requires SeparateAccount crediting",
            spec.product_code
        ));
    };

    // Count active living benefits (at most one).
    let lb_count = usize::from(spec.glwb.is_some())
        + usize::from(spec.gmab.is_some())
        + usize::from(spec.gmmb.is_some())
        + usize::from(spec.gmib.is_some());
    if lb_count > 1 {
        return Err(format!(
            "{}: VA nested kernel supports at most one living benefit per policy (found {lb_count})",
            spec.product_code
        ));
    }

    let mut alloc = [0.0_f64; 8];
    for class in AssetClass::ALL {
        alloc[class.index()] = inputs.allocation.get(&class).copied().unwrap_or(0.0);
    }

    let mut exp_factor = [1.0_f64; 8];
    for opt in options.iter().rev() {
        let e_m = monthly_equivalent(opt.expense_annual);
        exp_factor[opt.class.index()] = 1.0 - e_m;
    }

    // Subaccounts: read live split if present, else seed from allocation * account_value.
    let mut sa = [0.0_f64; 8];
    let live_split = state.subaccounts();
    if !live_split.is_empty() {
        for (val, opt) in live_split.iter().zip(options.iter()) {
            sa[opt.class.index()] += *val;
        }
    } else if state.account_value > 0.0 {
        for class in AssetClass::ALL {
            sa[class.index()] = state.account_value * alloc[class.index()];
        }
    }

    // GMDB encoding
    let gmdb_elected = u32::from(spec.gmdb.is_some());
    let (
        gmdb_fee_rate,
        gmdb_fee_freq,
        gmdb_fee_basis,
        gmdb_growth_kind,
        gmdb_step_freq,
        gmdb_stop_age,
        gmdb_stop_on_wd,
        gmdb_rollup_rate,
        gmdb_cap_multiple,
    ) = if let Some(g) = &spec.gmdb {
        let (gk, sf, sa_age, sw, rr, cm) = encode_growth(g.growth, state.per_policy_rollup_rate);
        (
            g.fee_rate,
            encode_freq(g.fee_frequency),
            encode_fee_basis(g.fee_basis),
            gk,
            sf,
            sa_age,
            sw,
            rr,
            cm,
        )
    } else {
        (0.0, 0, 0, 0, 0, 0, 0, 0.0, 0.0)
    };

    // Living benefit encoding
    let mut lb_kind = VaLivingBenefitKind::None;
    let mut lb_base = 0.0;
    let mut initial_lb_base = 0.0;
    let mut lb_fee_rate = 0.0;
    let mut lb_fee_freq = 0_u32;
    let mut lb_fee_basis = 0_u32;
    let mut lb_growth_kind = 0_u32;
    let mut lb_step_freq = 0_u32;
    let mut lb_stop_age = 0_u32;
    let mut lb_stop_on_wd = 0_u32;
    let mut lb_rollup_rate = 0.0;
    let mut lb_cap_multiple = 0.0;
    let mut wb_rate_or_gmib_rg = 0.0;
    let mut gmib_pv_factor = 0.0;
    let mut gawa_pct_initial = 0.0;
    let mut wd_start_age = 0_u32;
    let mut for_life_min_age = 0_u32;
    let mut gmab_auto_renew = 0_u32;
    let mut rider_term_months = state.rider_term_months;
    let mut gmwb_balance_or_gawa = 0.0;
    let mut gawa_rem_or_annuity_pay = 0.0;

    if let Some(glwb) = &spec.glwb {
        lb_kind = if glwb.finite_balance {
            VaLivingBenefitKind::FiniteGmwb
        } else {
            VaLivingBenefitKind::LifetimeGlwb
        };
        lb_base = state.gwb;
        initial_lb_base = state.initial_gwb_base;
        lb_fee_rate = glwb.fee_rate;
        lb_fee_freq = encode_freq(glwb.fee_frequency);
        lb_fee_basis = encode_fee_basis(glwb.fee_basis);
        let (gk, sf, sa_age, sw, rr, cm) = encode_growth(glwb.growth, state.per_policy_rollup_rate);
        lb_growth_kind = gk;
        lb_step_freq = sf;
        lb_stop_age = sa_age;
        lb_stop_on_wd = sw;
        lb_rollup_rate = rr;
        lb_cap_multiple = cm;
        wd_start_age = glwb.withdrawal_start_age;
        for_life_min_age = glwb.for_life_min_age;
        // Predict the attained age at the first due anniversary (matching
        // `DeferredAnnuityFamily::step_month`, which evaluates `gawa_pct_at`
        // when `due` first fires rather than at valuation date).
        let rem = inputs.clock.policy_month.saturating_sub(1) % 12;
        let months_to_first_anniv = if rem == 0 {
            if glwb.finite_balance && inputs.clock.policy_month <= 1 {
                12
            } else {
                0
            }
        } else {
            12 - rem
        };
        let next_anniv_age = (inputs.clock.attained_age_months + months_to_first_anniv) / 12;
        let first_wd_age = next_anniv_age.max(glwb.withdrawal_start_age);
        let eff_rate = state
            .per_policy_wb_rate
            .filter(|r| *r > 0.0)
            .unwrap_or_else(|| {
                if state.has_withdrawn && state.gawa_pct > 0.0 {
                    state.gawa_pct
                } else {
                    glwb.gawa_pct_at(first_wd_age)
                }
            });
        wb_rate_or_gmib_rg = eff_rate;
        gawa_pct_initial = eff_rate;
        if glwb.finite_balance {
            gmwb_balance_or_gawa = state.gmwb_balance;
            gawa_rem_or_annuity_pay = state.gawa;
        } else {
            gmwb_balance_or_gawa = state.gawa;
            gawa_rem_or_annuity_pay = state.gawa_remaining;
        }
    } else if let Some(gmab) = &spec.gmab {
        lb_kind = VaLivingBenefitKind::Gmab;
        lb_base = state.gmab_base;
        initial_lb_base = state.initial_gmab_base;
        lb_fee_rate = gmab.fee_rate;
        lb_fee_freq = encode_freq(gmab.fee_frequency);
        lb_fee_basis = encode_fee_basis(gmab.fee_basis);
        let (gk, sf, sa_age, sw, rr, cm) = encode_growth(gmab.growth, state.per_policy_rollup_rate);
        lb_growth_kind = gk;
        lb_step_freq = sf;
        lb_stop_age = sa_age;
        lb_stop_on_wd = sw;
        lb_rollup_rate = rr;
        lb_cap_multiple = cm;
        gmab_auto_renew = u32::from(gmab.auto_renew);
        if rider_term_months == 0 {
            rider_term_months = gmab.default_term_years * 12;
        }
    } else if let Some(gmmb) = &spec.gmmb {
        lb_kind = VaLivingBenefitKind::Gmmb;
        lb_base = state.gmmb_base;
        initial_lb_base = state.initial_gmmb_base;
        lb_fee_rate = gmmb.fee_rate;
        lb_fee_freq = encode_freq(gmmb.fee_frequency);
        lb_fee_basis = encode_fee_basis(gmmb.fee_basis);
        let (gk, sf, sa_age, sw, rr, cm) = encode_growth(gmmb.growth, state.per_policy_rollup_rate);
        lb_growth_kind = gk;
        lb_step_freq = sf;
        lb_stop_age = sa_age;
        lb_stop_on_wd = sw;
        lb_rollup_rate = rr;
        lb_cap_multiple = cm;
        if rider_term_months == 0 {
            rider_term_months = gmmb.default_term_years * 12;
        }
    } else if let Some(gmib) = &spec.gmib {
        lb_kind = match gmib.settlement {
            GmibSettlement::LumpSumPv => VaLivingBenefitKind::GmibLumpSum,
            GmibSettlement::LifeAnnuityStream => VaLivingBenefitKind::GmibLifeAnnuity,
        };
        lb_base = state.gmib_base;
        initial_lb_base = state.initial_gmib_base;
        lb_fee_rate = gmib.fee_rate;
        lb_fee_freq = encode_freq(gmib.fee_frequency);
        lb_fee_basis = encode_fee_basis(gmib.fee_basis);
        let (gk, sf, sa_age, sw, rr, cm) = encode_growth(gmib.growth, state.per_policy_rollup_rate);
        lb_growth_kind = gk;
        lb_step_freq = sf;
        lb_stop_age = sa_age;
        lb_stop_on_wd = sw;
        lb_rollup_rate = rr;
        lb_cap_multiple = cm;
        if rider_term_months == 0 {
            rider_term_months = gmib.default_term_years * 12;
        }
        let mat_month = state.maturity_month.unwrap_or(gmib.default_term_years * 12);
        // C8: at maturity month `T * 12` (end of policy year `T`), attained age
        // is `x + T`, i.e., `start_policy_year = mat_year + 1`.
        let mat_year = mat_month.saturating_sub(1) / 12 + 1;
        let payout_start_py = mat_year + 1;
        let payout_start_cy = inputs
            .clock
            .issue_year
            .map(|iy| iy + mat_month.saturating_sub(1) / 12 + 1);
        let a_guar = life_annuity_factor(
            inputs.annuitization_mortality,
            inputs.annuitization_underwriting,
            spec.issue_age,
            payout_start_py,
            payout_start_cy,
            gmib.guaranteed_rate,
        )
        .map_err(|e| format!("{}: {e}", spec.product_code))?;
        let r_val = gmib
            .valuation_discount_rate
            .unwrap_or(inputs.valuation_discount_rate);
        let a_val = life_annuity_factor(
            inputs.annuitization_mortality,
            inputs.annuitization_underwriting,
            spec.issue_age,
            payout_start_py,
            payout_start_cy,
            r_val,
        )
        .map_err(|e| format!("{}: {e}", spec.product_code))?;
        let rg = if a_guar > 0.0 { 1.0 / a_guar } else { 0.0 };
        wb_rate_or_gmib_rg = rg;
        gmib_pv_factor = rg * a_val;
        if state.annuitized {
            gawa_rem_or_annuity_pay = state.annual_annuity_payment;
        }
    }

    let mut sc = [0.0_f64; 8];
    for (idx, &rate) in spec.surrender_charge.iter().take(8).enumerate() {
        sc[idx] = rate;
    }

    let reb = encode_rebalancing(*rebalancing);
    let cfg_w0 = (spec.issue_age & 0xFF)
        | ((reb & 0xF) << 8)
        | (((lb_kind as u32) & 0xF) << 12)
        | ((gmdb_elected & 1) << 16)
        | ((gmab_auto_renew & 1) << 17)
        | ((gmdb_fee_basis & 1) << 18)
        | ((lb_fee_basis & 1) << 19)
        | ((gmdb_fee_freq & 3) << 20)
        | ((lb_fee_freq & 3) << 22)
        | ((gmdb_growth_kind & 3) << 24)
        | ((lb_growth_kind & 3) << 26)
        | ((gmdb_stop_on_wd & 1) << 28)
        | ((lb_stop_on_wd & 1) << 29);

    let cfg_w1 = (gmdb_step_freq & 3)
        | ((lb_step_freq & 3) << 2)
        | ((gmdb_stop_age & 0xFF) << 8)
        | ((lb_stop_age & 0xFF) << 16)
        | ((wd_start_age & 0xFF) << 24);

    let cfg_w2 = (for_life_min_age & 0xFF)
        | ((rider_term_months & 0xFFF) << 8)
        | ((inputs.horizon_months.min(0xFFF)) << 20);

    let cfg_w3 = u32::from(inputs.mort_cell_idx) | (u32::from(inputs.lapse_cell_idx) << 16);

    let mut flags = 0_u32;
    if state.has_withdrawn {
        flags |= FLAG_HAS_WITHDRAWN;
    }
    if state.depleted {
        flags |= FLAG_DEPLETED;
    }
    if state.annuitized {
        flags |= FLAG_ANNUITIZED;
    }
    if let Some(am) = state.annuitization_month {
        flags |= (am & 0xFFFF) << FLAG_ANNUITIZATION_MONTH_SHIFT;
    }

    let policy = VaPolicyF64 {
        alloc,
        exp_factor,
        me_plus_admin_monthly: (spec.me_rate + spec.admin_rate) / 12.0,
        free_withdrawal_pct: spec.free_withdrawal_pct,
        withdrawal_utilization: inputs.withdrawal_utilization,
        initial_gmdb_base: state.initial_gmdb_base,
        initial_lb_base,
        gmdb_fee_rate,
        gmdb_rollup_rate,
        gmdb_cap_multiple,
        lb_fee_rate,
        lb_rollup_rate,
        lb_cap_multiple,
        wb_rate_or_gmib_rg,
        gmib_pv_factor,
        single_premium: inputs.single_premium,
        gawa_pct_initial,
        maintenance_expense_monthly: 0.0,
        sc,
        cfg0: [cfg_w0, cfg_w1, cfg_w2, cfg_w3],
    };

    let opening = VaPathStateF64 {
        sa,
        account_value: state.account_value,
        gmdb_base: state.gmdb_base,
        lb_base,
        gmwb_balance_or_gawa,
        free_wd_base: state.free_wd_base,
        free_wd_remaining: state.free_wd_remaining,
        gawa_rem_or_annuity_pay,
        inforce: inputs.inforce,
        policy_month: inputs.clock.policy_month,
        attained_age_months: inputs.clock.attained_age_months,
        maturity_month: state.maturity_month.unwrap_or(0),
        flags,
    };

    Ok((policy, opening))
}

/// Output of one fused monthly VA transition (`f64`).
#[derive(Debug, Clone, Copy, Default)]
pub struct VaMonthOutcome {
    /// Expected insurer guarantee claims (`GMDB` excess + `GMWB/GLWB` shortfall
    /// + `GMAB` top-up + `GMMB`/`GMWB` maturity excess + `GMIB` payout).
    pub guarantee_claims: f64,
    /// Expected rider fees collected (`inforce * (gmdb_fee + lb_fee)`).
    pub rider_fees: f64,
    /// Expected total insurer fee revenue (`inforce * (contract_charges + gmdb_fee + lb_fee + wd_charge) + lapses * sc`).
    pub total_fees: f64,
    /// Expected company maintenance expenses (`inforce * maintenance_expense_monthly`; B5).
    pub expenses: f64,
}

/// Advance one VA policy by one policy month in `f64`, reproducing
/// `DeferredAnnuityFamily::contract_month` + `step_month` decrements.
///
/// Delegates directly to the IR-generated mirror
/// [`super::generated_va_kernel::step_va_month_f64`], emitted from the same
/// [`super::va_kernel_ir::VaKernelSpec`] as `va_inner_loop.wgsl` (#455).
#[inline]
pub fn step_va_month_f64(
    state: &mut VaPathStateF64,
    p: &VaPolicyF64,
    returns: &[f64; 8],
    q_m: f64,
    w_m_base: f64,
) -> VaMonthOutcome {
    super::generated_va_kernel::step_va_month_f64(state, p, returns, q_m, w_m_base)
}

/// Configuration for a monthly nested-stochastic VA valuation run.
#[derive(Debug, Clone)]
pub struct VaNestedConfig {
    /// Requested switch-point outer months `0..=outer_months` (sorted ascending).
    /// E.g., `vec![0]` for single valuation date, `(0..=360).collect()` for full
    /// monthly brute force, or `(0..=360).step_by(3).collect()` for quarterly.
    pub switch_points: Vec<u32>,
    /// Number of outer projection months (typically `360`).
    pub outer_months: u32,
    /// Maximum inner projection months from valuation date `t = 0` (typically `360`).
    pub max_inner_months: u32,
    /// Stride (years) per mortality cell row.
    pub mort_stride: u32,
    /// Stride (years) per lapse cell row.
    pub lapse_stride: u32,
    /// Valuation PV metric to accumulate along each inner path.
    pub metric: VaValuationMetric,
}

/// Summary statistics at one switch point across all inner scenarios.
#[derive(Debug, Clone, PartialEq)]
pub struct VaSwitchPointStats {
    pub switch_point_month: u32,
    pub mean: f64,
    pub cte70: f64,
    pub cte95: f64,
    pub p05: f64,
    pub p25: f64,
    pub p50: f64,
    pub p75: f64,
    pub p95: f64,
    /// Aggregate block PV for each inner scenario `0..num_scenarios`.
    pub scenario_pvs: Vec<f64>,
}

/// Complete output of one outer scenario's nested stochastic VA valuation.
#[derive(Debug, Clone)]
pub struct VaNestedResult {
    pub switch_points: Vec<VaSwitchPointStats>,
    pub used_gpu: bool,
    pub elapsed_ms: f64,
}

/// Compute mean, CTE70, CTE95, and percentiles for one switch point's
/// per-scenario aggregate PV vector.
pub fn summarize_switch_point_pvs(
    switch_point_month: u32,
    scenario_pvs: Vec<f64>,
) -> VaSwitchPointStats {
    let n = scenario_pvs.len();
    if n == 0 {
        return VaSwitchPointStats {
            switch_point_month,
            mean: 0.0,
            cte70: 0.0,
            cte95: 0.0,
            p05: 0.0,
            p25: 0.0,
            p50: 0.0,
            p75: 0.0,
            p95: 0.0,
            scenario_pvs,
        };
    }
    let mut sorted = scenario_pvs.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mean = sorted.iter().sum::<f64>() / n as f64;
    let cte = |level: f64| -> f64 {
        let tail = (((1.0 - level) * n as f64).ceil() as usize).clamp(1, n);
        sorted[n - tail..].iter().sum::<f64>() / tail as f64
    };
    let pct = |p: f64| -> f64 {
        let idx = ((p * (n - 1) as f64).round() as usize).min(n - 1);
        sorted[idx]
    };
    VaSwitchPointStats {
        switch_point_month,
        mean,
        cte70: cte(0.70),
        cte95: cte(0.95),
        p05: pct(0.05),
        p25: pct(0.25),
        p50: pct(0.50),
        p75: pct(0.75),
        p95: pct(0.95),
        scenario_pvs,
    }
}

/// Fused Rayon-parallel `f64` CPU engine for monthly nested-stochastic VA.
///
/// - `rw_returns`: `[outer_months]` outer real-world monthly return vectors.
/// - `rn_returns`: `[num_scenarios * max_inner_months]` inner risk-neutral
///   monthly return vectors, indexed as `n * max_inner_months + t`.
/// - `rn_disc`: `[num_scenarios * (max_inner_months + 1)]` cumulative discount
///   factors `D(0, t)` from valuation date `0` (`D(0, 0) = 1.0`), indexed as
///   `n * (max_inner_months + 1) + t`.
/// - `mortality_table`: `[num_mort_cells * mort_stride]` precomputed compound
///   monthly `q_m` by policy year.
/// - `lapse_table`: `[num_lapse_cells * lapse_stride]` precomputed compound
///   monthly `w_m` by policy year (empty = zero lapse).
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_cpu_f64(
    policies: &[VaPolicyF64],
    openings: &[VaPathStateF64],
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
) -> VaNestedResult {
    let t0 = std::time::Instant::now();
    let num_sp = config.switch_points.len();
    let max_t = config.max_inner_months as usize;
    let disc_stride = max_t + 1;
    let mort_stride = config.mort_stride as usize;
    let lapse_stride = config.lapse_stride as usize;

    // Map outer month -> snapshot slot (u32::MAX if not snapshotted).
    let mut month_to_slot = vec![u32::MAX; config.outer_months as usize + 1];
    for (slot, &sp) in config.switch_points.iter().enumerate() {
        if (sp as usize) < month_to_slot.len() {
            month_to_slot[sp as usize] = slot as u32;
        }
    }

    let is_gpvad = config.metric == VaValuationMetric::Ag43Gpvad;
    // For linear metrics (GuaranteeClaimsPv / NetGuaranteeCostPv), reduce PV[sp, n] directly.
    // For Ag43Gpvad (B5), aggregate discounted monthly block net cash outflows
    // `cf[sp, n, t] = sum_i (claims + expenses - total_fees) * disc[t]` across ALL policies
    // in the block first, then compute the block-level maximum cumulative deficiency
    // `max_{t >= sp} sum_{u=sp..=t} cf[sp, n, u]` (matching AG 43 / VM-21 and UL GPVAD).
    let acc_len = if is_gpvad {
        num_sp * num_scenarios * max_t
    } else {
        num_sp * num_scenarios
    };

    // Parallel reduction across policies (each policy keeps its own tiny
    // snapshot vector in L1/L2 cache).
    let agg: Vec<f64> = policies
        .par_iter()
        .zip(openings.par_iter())
        .fold(
            || vec![0.0_f64; acc_len],
            |mut acc, (p, open)| {
                let horizon = (p.horizon_months() as usize).min(max_t);
                let mort_cell = p.mort_cell_idx() as u32;
                let lapse_cell = p.lapse_cell_idx() as u32;
                let mort_stride_u32 = mort_stride as u32;
                let lapse_stride_u32 = lapse_stride as u32;
                let lookup_q = |pm: u32| -> f64 {
                    lookup_va_table_f64(mortality_table, 0, mort_cell, mort_stride_u32, pm)
                };
                let lookup_w = |pm: u32| -> f64 {
                    lookup_va_table_f64(lapse_table, 0, lapse_cell, lapse_stride_u32, pm)
                };

                // 1. Walk outer backbone once and snapshot at requested switch points.
                let mut snaps = vec![VaPathStateF64::default(); num_sp];
                let mut snap_valid = vec![false; num_sp];
                let mut s = *open;
                if month_to_slot[0] != u32::MAX {
                    let slot = month_to_slot[0] as usize;
                    snaps[slot] = s;
                    snap_valid[slot] = va_state_is_live_f64(s.flags, s.inforce);
                }
                let outer_end = (config.outer_months as usize)
                    .min(horizon)
                    .min(rw_returns.len());
                for (t, rw_r) in rw_returns.iter().enumerate().take(outer_end) {
                    if !va_state_is_live_f64(s.flags, s.inforce) {
                        break;
                    }
                    let q_m = lookup_q(s.policy_month);
                    let w_m = lookup_w(s.policy_month);
                    step_va_month_f64(&mut s, p, rw_r, q_m, w_m);
                    let next_month = t + 1;
                    if next_month < month_to_slot.len() && month_to_slot[next_month] != u32::MAX {
                        let slot = month_to_slot[next_month] as usize;
                        snaps[slot] = s;
                        snap_valid[slot] = va_state_is_live_f64(s.flags, s.inforce);
                    }
                }

                // 2. Evaluate all inner continuations from every valid snapshot,
                //    truncating at this policy's own horizon (ragged work).
                for (slot, &sp_u32) in config.switch_points.iter().enumerate() {
                    if !snap_valid[slot] {
                        continue;
                    }
                    let sp = sp_u32 as usize;
                    if sp >= horizon {
                        continue;
                    }
                    let row_off = slot * num_scenarios;
                    for n in 0..num_scenarios {
                        let mut st = snaps[slot];
                        let rn_off = n * max_t;
                        let d_off = n * disc_stride;
                        let inv_d_sp = 1.0 / rn_disc[d_off + sp];
                        if is_gpvad {
                            let cf_base = (row_off + n) * max_t;
                            for t in sp..horizon {
                                if !va_state_is_live_f64(st.flags, st.inforce) {
                                    break;
                                }
                                let q_m = lookup_q(st.policy_month);
                                let w_m = lookup_w(st.policy_month);
                                let out = step_va_month_f64(
                                    &mut st,
                                    p,
                                    &rn_returns[rn_off + t],
                                    q_m,
                                    w_m,
                                );
                                let disc = rn_disc[d_off + t + 1] * inv_d_sp;
                                acc[cf_base + t] +=
                                    (out.guarantee_claims + out.expenses - out.total_fees) * disc;
                            }
                        } else {
                            let mut pv = 0.0_f64;
                            for t in sp..horizon {
                                if !va_state_is_live_f64(st.flags, st.inforce) {
                                    break;
                                }
                                let q_m = lookup_q(st.policy_month);
                                let w_m = lookup_w(st.policy_month);
                                let out = step_va_month_f64(
                                    &mut st,
                                    p,
                                    &rn_returns[rn_off + t],
                                    q_m,
                                    w_m,
                                );
                                let disc = rn_disc[d_off + t + 1] * inv_d_sp;
                                match config.metric {
                                    VaValuationMetric::GuaranteeClaimsPv => {
                                        pv += out.guarantee_claims * disc;
                                    }
                                    VaValuationMetric::NetGuaranteeCostPv => {
                                        pv += (out.guarantee_claims - out.rider_fees) * disc;
                                    }
                                    VaValuationMetric::Ag43Gpvad => unreachable!(),
                                }
                            }
                            acc[row_off + n] += pv;
                        }
                    }
                }
                acc
            },
        )
        .reduce(
            || vec![0.0_f64; acc_len],
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(b.iter()) {
                    *x += *y;
                }
                a
            },
        );

    let switch_points = config
        .switch_points
        .iter()
        .enumerate()
        .map(|(slot, &sp)| {
            if is_gpvad {
                let sp_usize = (sp as usize).min(max_t);
                let mut scenario_pvs = Vec::with_capacity(num_scenarios);
                for n in 0..num_scenarios {
                    let cf_base = (slot * num_scenarios + n) * max_t;
                    let mut cum_pv = 0.0_f64;
                    let mut max_def = 0.0_f64;
                    for t in sp_usize..max_t {
                        cum_pv += agg[cf_base + t];
                        if cum_pv > max_def {
                            max_def = cum_pv;
                        }
                    }
                    scenario_pvs.push(max_def);
                }
                summarize_switch_point_pvs(sp, scenario_pvs)
            } else {
                let start = slot * num_scenarios;
                summarize_switch_point_pvs(sp, agg[start..start + num_scenarios].to_vec())
            }
        })
        .collect();

    VaNestedResult {
        switch_points,
        used_gpu: false,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

/// Deterministic 64-bit word-mixed content fingerprint over `(rn_returns, rn_disc)`
/// bit patterns and lengths (#478).
///
/// Uses 64-bit word-at-a-time splitmix-style mixing (one multiply per `f64`
/// instead of byte-by-byte FNV-1a) and can be computed once on an immutable
/// scenario batch and passed into [`super::run_va_nested_grouped_with_digest`]
/// so repeated dispatches validate [`super::GpuVaScenarioBuffer`] in O(1).
pub fn va_scenario_content_hash(rn_returns: &[[f64; 8]], rn_disc: &[f64]) -> u64 {
    const SEED: u64 = 0x9e37_79b9_7f4a_7c15;
    const MULT1: u64 = 0xbf58_476d_1ce4_e5b9;
    const MULT2: u64 = 0x94d0_49bb_1331_11eb;
    let mut h = SEED ^ (rn_returns.len() as u64).wrapping_mul(MULT1);
    #[inline(always)]
    fn mix(h: u64, v: u64) -> u64 {
        let mut x = h ^ v.wrapping_add(SEED);
        x = (x ^ (x >> 30)).wrapping_mul(MULT1);
        x ^ (x >> 27)
    }
    for row in rn_returns {
        for &val in &row[..7] {
            h = mix(h, val.to_bits());
        }
    }
    h = mix(h, (rn_disc.len() as u64).wrapping_mul(MULT2));
    for &val in rn_disc {
        h = mix(h, val.to_bits());
    }
    h = (h ^ (h >> 30)).wrapping_mul(MULT2);
    h ^ (h >> 31)
}

#[cfg(test)]
mod digest_tests {
    use super::va_scenario_content_hash;

    #[test]
    fn va_scenario_content_hash_is_deterministic_and_sensitive_to_1_ulp_and_len() {
        let mut ret = vec![[0.01_f64, -0.02, 0.005, 0.0, 0.0, 0.0, 0.0, 0.0]; 16];
        let mut disc = vec![0.995_f64; 17];
        let h0 = va_scenario_content_hash(&ret, &disc);
        assert_eq!(h0, va_scenario_content_hash(&ret, &disc));

        // 1-ULP perturbation in returns changes digest
        ret[9][2] = f64::from_bits(ret[9][2].to_bits() + 1);
        assert_ne!(h0, va_scenario_content_hash(&ret, &disc));
        ret[9][2] = f64::from_bits(ret[9][2].to_bits() - 1);
        assert_eq!(h0, va_scenario_content_hash(&ret, &disc));

        // 1-ULP perturbation in discounts changes digest
        disc[12] = f64::from_bits(disc[12].to_bits() + 1);
        assert_ne!(h0, va_scenario_content_hash(&ret, &disc));
        disc[12] = f64::from_bits(disc[12].to_bits() - 1);

        // Length change changes digest
        assert_ne!(h0, va_scenario_content_hash(&ret[..15], &disc));
        assert_ne!(h0, va_scenario_content_hash(&ret, &disc[..16]));
    }
}
