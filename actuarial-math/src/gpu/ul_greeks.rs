//! Forward-mode chunked AD Greeks & curve-coupled KRD for Universal Life
//! (`KernelId::UlStandardGreeks`, `spec/ad-chunking-and-ul-greeks` Phase 2).
//!
//! Each device chunk packs up to `GPU_DUAL_LANES = 3` simultaneous sensitivities
//! into `Dual<f64, 3>` (CPU) or `vec4<f32>` (GPU), propagating tangents through:
//! 1. Stage 1: `al_rate_paths::generate_al_credited_rate_paths_dual_month_major`,
//! 2. Stage 2: `generated_ul_greeks_kernel` / `ul_greeks_inner_loop.wgsl` (with
//!    per-pair discontinuity tracking for `av <= 0 && !lapse_protected` and
//!    `nlg_active` flips), and
//! 3. Stage 3: `gpvad::gpvad_scenario_reserve_generic` + `aggregate_cte_dual`.
//!
//! `UlSensitivity::DiscountOnlyRho` executes purely on the host (`0` device
//! dispatches) via `gpvad_discount_only_rho_cte`.

use std::collections::BTreeMap;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ad::{
    AdChunk, AdChunkAccumulator, AdChunkPlan, Dual, FullEngineGreeksPolicy, GPU_DUAL_LANES,
    GreeksMethod, merge_greeks_method, merge_greeks_model_tiers,
};
use crate::gpvad::{
    AccumulationMode, DiscountPathSource, ReserveModelTier, ScenarioReserveInputs,
    ScenarioReserveInputsGeneric, aggregate_cte_dual, gpvad_discount_only_rho_cte,
    gpvad_scenario_reserve, gpvad_scenario_reserve_generic,
};
use crate::scenario::GeneratedScenario;

use super::aggregate::{AggregateReservePaths, VM20_SR_DISCOUNT_FACTOR, vm20_sr_discount_table};
use super::al_rate_paths::{
    AlRateLaneShock, AlRatePathConfig, curve_key_rate_tent_weight,
    generate_al_credited_rate_paths_dual_month_major, risk_free_key_rate_tent_weight,
    validate_key_rate_tenor_on_curve,
};
use super::generated_ul_greeks_kernel::project_pair_ncf_dual_f64_into;
use super::kernel_ir::{
    UL_LANE_COI_SCALE, UL_LANE_EXPENSE_SCALE, UL_LANE_LAPSE, UL_LANE_MORTALITY, UL_LANE_NONE,
    UL_LANE_RATE_PATH,
};
use super::{
    AuxTableRefs, GpuCellTableInput, GpuInnerLoopConfig, PairProjectionParams, UlPolicyInputF64,
};

/// Sensitivity key for Universal Life forward-mode AD Greeks (`REQ-203`).
///
/// Units:
/// - `DiscountOnlyRho`, `FullAlRho`, `CreditingSpread`, `KeyRateTenor(t)`:
///   `∂(Reserve) / ∂r` per unit (`1.0` = 100%) annual rate shift.
/// - `Mortality`, `Lapse`, `CoiScale`, `ExpenseScale`:
///   `∂(Reserve) / ∂s` for multiplicative scale `(1 + s)` evaluated at `s = 0`
///   (multiply by `0.01` for a +1% relative shock).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UlSensitivity {
    /// Host-only parallel annual discount-rate shift in `gpvad.rs` (`0` device dispatches).
    DiscountOnlyRho,
    /// Full A/L parallel yield-curve & short-rate shift (`al_rate_paths` → UL kernel → `gpvad`).
    FullAlRho,
    /// `+1.0` annual credited-rate spread shift holding earned & discount rates fixed.
    CreditingSpread,
    /// Multiplicative mortality rate (`qx`) shift.
    Mortality,
    /// Multiplicative voluntary lapse rate (`lapse_rate`) shift.
    Lapse,
    /// Multiplicative COI rate (`coi_rate`) shift.
    CoiScale,
    /// Multiplicative unit expense (`expense_per_unit`) shift.
    ExpenseScale,
    /// Curve-coupled key-rate tent shock at par tenor `tenor_months` (feeding `#449`).
    KeyRateTenor(u32),
}

impl UlSensitivity {
    /// Whether this sensitivity is evaluated strictly on the host with zero
    /// device dispatches (`REQ-001`, `REQ-203`).
    #[inline]
    pub const fn is_host_only(self) -> bool {
        matches!(self, Self::DiscountOnlyRho)
    }

    /// Whether this sensitivity perturbs scenario credited/earned rate paths.
    #[inline]
    pub const fn is_rate_path(self) -> bool {
        matches!(
            self,
            Self::FullAlRho | Self::CreditingSpread | Self::KeyRateTenor(_)
        )
    }

    /// Map to the WGSL/Rust `lane_kind` uniform code in `kernel_ir.rs`.
    #[inline]
    pub const fn lane_kind(self) -> u32 {
        match self {
            Self::DiscountOnlyRho => UL_LANE_NONE,
            Self::Mortality => UL_LANE_MORTALITY,
            Self::Lapse => UL_LANE_LAPSE,
            Self::ExpenseScale => UL_LANE_EXPENSE_SCALE,
            Self::CoiScale => UL_LANE_COI_SCALE,
            Self::FullAlRho | Self::CreditingSpread | Self::KeyRateTenor(_) => UL_LANE_RATE_PATH,
        }
    }

    /// Map to the WGSL `lane_param` uniform payload (`tenor_months` for KRD).
    #[inline]
    pub const fn lane_param(self) -> u32 {
        match self {
            Self::KeyRateTenor(t) => t,
            _ => 0,
        }
    }

    /// Map to the corresponding [`AlRateLaneShock`] for Stage 1 rate-path AD.
    #[inline]
    pub const fn to_al_rate_shock(self) -> AlRateLaneShock {
        match self {
            Self::FullAlRho => AlRateLaneShock::ParallelRateShift,
            Self::CreditingSpread => AlRateLaneShock::CreditingSpread,
            Self::KeyRateTenor(tenor_months) => AlRateLaneShock::KeyRateTent { tenor_months },
            _ => AlRateLaneShock::None,
        }
    }

    /// Canonical string key for JSON/TOML map serialization.
    pub fn to_key_string(self) -> String {
        match self {
            Self::DiscountOnlyRho => "discount_only_rho".to_string(),
            Self::FullAlRho => "full_al_rho".to_string(),
            Self::CreditingSpread => "crediting_spread".to_string(),
            Self::Mortality => "mortality".to_string(),
            Self::Lapse => "lapse".to_string(),
            Self::CoiScale => "coi_scale".to_string(),
            Self::ExpenseScale => "expense_scale".to_string(),
            Self::KeyRateTenor(t) => format!("key_rate_tenor:{t}"),
        }
    }

    /// Parse a canonical string key produced by [`Self::to_key_string`].
    pub fn from_key_string(s: &str) -> Result<Self, String> {
        if let Some(rest) = s.strip_prefix("key_rate_tenor:") {
            let t: u32 = rest
                .parse()
                .map_err(|_| format!("invalid key_rate_tenor key '{s}'"))?;
            return Ok(Self::KeyRateTenor(t));
        }
        match s {
            "discount_only_rho" => Ok(Self::DiscountOnlyRho),
            "full_al_rho" => Ok(Self::FullAlRho),
            "crediting_spread" => Ok(Self::CreditingSpread),
            "mortality" => Ok(Self::Mortality),
            "lapse" => Ok(Self::Lapse),
            "coi_scale" => Ok(Self::CoiScale),
            "expense_scale" => Ok(Self::ExpenseScale),
            other => Err(format!("unknown UlSensitivity key '{other}'")),
        }
    }
}

/// String-keyed serde helper for `BTreeMap<UlSensitivity, f64>` (JSON/TOML safe).
pub mod serde_ul_sensitivity_map {
    use super::UlSensitivity;
    use serde::{Deserializer, Serializer, de::Error as _};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<UlSensitivity, f64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let string_map: BTreeMap<String, f64> =
            map.iter().map(|(k, &v)| (k.to_key_string(), v)).collect();
        serde::Serialize::serialize(&string_map, serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<UlSensitivity, f64>, D::Error> {
        let string_map: BTreeMap<String, f64> = serde::Deserialize::deserialize(deserializer)?;
        let mut out = BTreeMap::new();
        for (k, v) in string_map {
            let key = UlSensitivity::from_key_string(&k).map_err(D::Error::custom)?;
            out.insert(key, v);
        }
        Ok(out)
    }
}

/// Handling policy when the UL dual kernel detects discontinuous payoff jumps
/// (`av <= 0 && !lapse_protected` termination, `nlg_active` flip, or optional
/// proximity band breach) (`spec/ad-chunking-and-ul-greeks` REQ-204).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscontinuityPolicy {
    /// Re-evaluate affected device sensitivities via central-FD bump-and-revalue
    /// on `UlStandard` and record `method = GreeksMethod::BumpAndRevalueFallback`.
    #[default]
    FallbackToBumpAndRevalue,
    /// Fail loudly when `jump_events > 0`.
    Refuse,
}

/// Configuration for opt-in Universal Life stochastic AD Greeks (`REQ-204`, `REQ-205`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UlGreeksConfig {
    /// Master opt-in switch (default `false`; disabled runs remain 0-ULP identical).
    #[serde(default)]
    pub enabled: bool,
    /// Requested sensitivities. Duplicate keys are rejected loudly by [`Self::chunk_plan`].
    /// When `enabled` is `true` and empty, defaults to `[DiscountOnlyRho, FullAlRho, Mortality, Lapse]`.
    #[serde(default)]
    pub sensitivities: Vec<UlSensitivity>,
    /// Policy when `jump_events > 0` (default `FallbackToBumpAndRevalue`).
    #[serde(default)]
    pub discontinuity_policy: DiscontinuityPolicy,
    /// Policy when a block's reported reserve tier is `ReserveModelTier::FullEngine`
    /// (default `Refuse`, `REQ-011`).
    #[serde(default)]
    pub full_engine_policy: FullEngineGreeksPolicy,
    /// Proximity guard fraction of `face_amount` around `av == 0`, `shadow_av == 0`,
    /// and banded-COI NAAR thresholds (default `1e-3`, i.e., 0.1% of face amount;
    /// set `0.0` explicitly to check only exact base-path terminations, NLG flips,
    /// and banded-COI band switches).
    #[serde(default = "default_ul_proximity_eps")]
    pub proximity_eps: f64,
    /// Central finite-difference step used by `DiscontinuityPolicy::FallbackToBumpAndRevalue`
    /// (default `1e-3`: 10 bp for additive rate shocks and 0.1% for multiplicative tables,
    /// providing ~8,400× margin above `f32` machine epsilon on GPU tables).
    #[serde(default = "default_ul_bump_step")]
    pub bump_step: f64,
}

/// Default proximity guard (`0.1%` of `face_amount`) for UL discontinuity gating.
pub const DEFAULT_UL_PROXIMITY_EPS: f64 = 1e-3;

/// Default central-FD step (`1e-3` = 10 bp rates / 0.1% table scale) for UL discontinuity fallback.
pub const DEFAULT_UL_BUMP_STEP: f64 = 1e-3;

fn default_ul_proximity_eps() -> f64 {
    DEFAULT_UL_PROXIMITY_EPS
}

fn default_ul_bump_step() -> f64 {
    DEFAULT_UL_BUMP_STEP
}

impl Default for UlGreeksConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sensitivities: Vec::new(),
            discontinuity_policy: DiscontinuityPolicy::default(),
            full_engine_policy: FullEngineGreeksPolicy::Refuse,
            proximity_eps: default_ul_proximity_eps(),
            bump_step: default_ul_bump_step(),
        }
    }
}

impl UlGreeksConfig {
    /// Effective sensitivity list (defaults to `[DiscountOnlyRho, FullAlRho, Mortality, Lapse]`
    /// when `sensitivities` is empty).
    pub fn effective_sensitivities(&self) -> Vec<UlSensitivity> {
        if self.sensitivities.is_empty() {
            vec![
                UlSensitivity::DiscountOnlyRho,
                UlSensitivity::FullAlRho,
                UlSensitivity::Mortality,
                UlSensitivity::Lapse,
            ]
        } else {
            self.sensitivities.clone()
        }
    }

    /// Build and validate the 3-lane [`AdChunkPlan`], rejecting duplicate keys,
    /// negative/non-finite `proximity_eps`, or non-positive `bump_step`.
    pub fn chunk_plan(&self) -> Result<AdChunkPlan<UlSensitivity>, String> {
        if !self.proximity_eps.is_finite() || self.proximity_eps < 0.0 {
            return Err(format!(
                "ul_greeks.proximity_eps must be finite and >= 0.0, got {}",
                self.proximity_eps
            ));
        }
        if !self.bump_step.is_finite() || self.bump_step <= 0.0 {
            return Err(format!(
                "ul_greeks.bump_step must be finite and > 0.0, got {}",
                self.bump_step
            ));
        }
        let keys = self.effective_sensitivities();
        AdChunkPlan::new(&keys, UlSensitivity::is_host_only)
    }
}

/// 64-byte uniform parameter struct matching `ul_greeks_inner_loop.wgsl` `struct Params`.
pub use super::generated_schema::UlGreeksUniformParams;

/// Compact block-level UL stochastic reserve + Greeks output (`REQ-010`, `REQ-205`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UlBlockGreeks {
    /// Authoritative primal CTE reserve (from chunk 0 / primal path).
    pub block_reserve: f64,
    /// Per-scenario primal reserves (compact for remote worker return).
    pub scenario_reserves: Vec<f64>,
    /// Keyed sensitivity results (`∂(block_reserve) / ∂θ`).
    #[serde(with = "serde_ul_sensitivity_map")]
    pub sensitivities: BTreeMap<UlSensitivity, f64>,
    /// Count of `(policy, scenario)` pairs triggering a discontinuity event.
    pub jump_events: u64,
    /// Number of scenarios whose GPVAD binding horizon sat on a tie.
    pub binding_tie_scenarios: usize,
    /// `true` when the CTE cutoff sat on a scenario-reserve tie.
    pub cte_boundary_tie: bool,
    /// Number of 3-lane device chunks executed (`0` if only `DiscountOnlyRho`).
    pub chunk_count: usize,
    /// Reserve model tier that produced the block's reported reserve (`REQ-010`).
    pub reserve_model_tier: ReserveModelTier,
    /// Model tier that produced these Greeks (`REQ-010`).
    pub greeks_model_tier: ReserveModelTier,
    /// Computation method (`AdForward`, `BumpAndRevalueFallback`, `FullEngineBump`).
    pub method: GreeksMethod,
    /// Accumulation mode used to produce the cash-flow matrix.
    pub accumulation_mode: AccumulationMode,
}

impl UlBlockGreeks {
    /// Merge another subgroup or block's additive UL Greeks into `self`
    /// (used for `CteAggregationGrouping::ProductKey` subgroups and multi-block
    /// `ScenarioSummary` aggregation).
    pub fn merge_subgroup(&mut self, other: &Self) {
        self.block_reserve += other.block_reserve;
        if self.scenario_reserves.len() == other.scenario_reserves.len() {
            for (a, &b) in self
                .scenario_reserves
                .iter_mut()
                .zip(other.scenario_reserves.iter())
            {
                *a += b;
            }
        }
        for (&k, &v) in &other.sensitivities {
            *self.sensitivities.entry(k).or_insert(0.0) += v;
        }
        self.jump_events = self.jump_events.saturating_add(other.jump_events);
        self.binding_tie_scenarios = self
            .binding_tie_scenarios
            .saturating_add(other.binding_tie_scenarios);
        self.cte_boundary_tie |= other.cte_boundary_tie;
        self.chunk_count = self.chunk_count.max(other.chunk_count);
        let (res_tier, grk_tier) = merge_greeks_model_tiers(
            (self.reserve_model_tier, self.greeks_model_tier),
            (other.reserve_model_tier, other.greeks_model_tier),
        );
        self.reserve_model_tier = res_tier;
        self.greeks_model_tier = grk_tier;
        self.method = merge_greeks_method(self.method, other.method);
        if other.accumulation_mode == AccumulationMode::GpuWorkgroupF32Neumaier {
            self.accumulation_mode = AccumulationMode::GpuWorkgroupF32Neumaier;
        }
    }
}

/// Rate-path input source for UL AD Greeks and discontinuity bump-and-revalue fallback.
pub enum UlGreeksRateSource<'a> {
    /// Full CIR/ESG scenarios rolled through `al_rate_paths` (production & KRD path).
    AlScenarios {
        scenarios: &'a [GeneratedScenario],
        al_config: &'a AlRatePathConfig,
        discount_source: DiscountPathSource,
    },
    /// Pre-built month-major rate paths (synthetic/flat tests without A/L roll-forward).
    Prebuilt(&'a AggregateReservePaths),
}

/// Precomputed per-chunk `Dual<f64, 3>` month-major rate inputs shared by CPU and GPU runners.
pub struct UlChunkDualRates {
    pub credited_mm: Vec<Dual<f64, GPU_DUAL_LANES>>,
    pub earned_mm: Vec<Dual<f64, GPU_DUAL_LANES>>,
    pub discount_ym: Vec<Dual<f64, GPU_DUAL_LANES>>,
    pub primal_paths: AggregateReservePaths,
}

fn one_year_yield_and_tent_weight(
    curve: &[(u32, f64)],
    short_rate: f64,
    tenor_months: u32,
) -> (f64, f64) {
    if curve.is_empty() {
        return (
            short_rate,
            risk_free_key_rate_tent_weight(curve, tenor_months),
        );
    }
    let val = crate::interest::interpolate_linear_months(curve, 12.0).unwrap_or(short_rate);
    (val, curve_key_rate_tent_weight(curve, tenor_months, 12.0))
}

fn naer_discount_table_dual(
    earned_mm: &[Dual<f64, GPU_DUAL_LANES>],
    num_scenarios: usize,
    max_months: usize,
) -> Vec<Dual<f64, GPU_DUAL_LANES>> {
    let years = max_months.div_ceil(12);
    let mut out = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); years * num_scenarios];
    for s in 0..num_scenarios {
        for y in 0..years {
            let start = y * 12;
            let end = (start + 12).min(max_months);
            let count = end - start;
            let mut prod = Dual::<f64, GPU_DUAL_LANES>::constant(1.0);
            for m in start..end {
                prod *= Dual::constant(1.0) + earned_mm[m * num_scenarios + s];
            }
            out[y * num_scenarios + s] = if count == 12 {
                prod - Dual::constant(1.0)
            } else {
                // Match `naer_discount_table` annualization for partial final year.
                prod.powf(Dual::constant(12.0 / count as f64)) - Dual::constant(1.0)
            };
        }
    }
    out
}

/// Build `Dual<f64, 3>` credited, earned, and annual discount tables for one 3-lane chunk.
pub fn build_ul_chunk_dual_rates(
    rate_source: &UlGreeksRateSource<'_>,
    chunk: &AdChunk<UlSensitivity>,
    num_scenarios: u32,
    max_months: u32,
) -> Result<UlChunkDualRates, String> {
    let s = num_scenarios as usize;
    let m_max = max_months as usize;
    let years = AggregateReservePaths::num_years(max_months);

    match rate_source {
        UlGreeksRateSource::AlScenarios {
            scenarios,
            al_config,
            discount_source,
        } => {
            if scenarios.len() != s {
                return Err(format!(
                    "scenarios len ({}) != num_scenarios ({s})",
                    scenarios.len()
                ));
            }
            for &opt in &chunk.slots {
                if let Some(UlSensitivity::KeyRateTenor(t)) = opt {
                    for (si, sc) in scenarios.iter().enumerate() {
                        let curve = sc
                            .months
                            .first()
                            .map(|m| m.yield_curve.as_slice())
                            .unwrap_or(&[]);
                        validate_key_rate_tenor_on_curve(curve, t)
                            .map_err(|e| format!("scenario {si}: {e}"))?;
                    }
                }
            }
            let shocks = std::array::from_fn(|j| {
                chunk.slots[j]
                    .map(UlSensitivity::to_al_rate_shock)
                    .unwrap_or(AlRateLaneShock::None)
            });
            let dual_paths = generate_al_credited_rate_paths_dual_month_major(
                scenarios, al_config, max_months, shocks, false,
            );
            let discount_ym = match discount_source {
                DiscountPathSource::Vm20Treasury105 => {
                    let mut table = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); years * s];
                    for (si, scenario) in scenarios.iter().enumerate() {
                        for y in 0..years {
                            let mo_idx = (y * 12).min(scenario.months.len().saturating_sub(1));
                            let (one_yr, d_lanes) = if let Some(mo) = scenario.months.get(mo_idx) {
                                let base = one_year_yield_and_tent_weight(
                                    &mo.yield_curve,
                                    mo.risk_free_rate,
                                    12,
                                )
                                .0;
                                let d = std::array::from_fn(|j| match chunk.slots[j] {
                                    Some(UlSensitivity::FullAlRho) => VM20_SR_DISCOUNT_FACTOR,
                                    Some(UlSensitivity::KeyRateTenor(t)) => {
                                        one_year_yield_and_tent_weight(
                                            &mo.yield_curve,
                                            mo.risk_free_rate,
                                            t,
                                        )
                                        .1 * VM20_SR_DISCOUNT_FACTOR
                                    }
                                    _ => 0.0,
                                });
                                (base * VM20_SR_DISCOUNT_FACTOR, d)
                            } else {
                                (0.0, [0.0; GPU_DUAL_LANES])
                            };
                            table[y * s + si] = Dual {
                                val: one_yr,
                                d: d_lanes,
                            };
                        }
                    }
                    table
                }
                DiscountPathSource::NetAssetEarnedRate => {
                    naer_discount_table_dual(&dual_paths.earned_rates_dual, s, m_max)
                }
                DiscountPathSource::Flat => {
                    return Err(
                        "UlGreeksRateSource::AlScenarios requires Vm20Treasury105 or NetAssetEarnedRate discount_source"
                            .to_string(),
                    );
                }
            };
            let primal_disc: Vec<f64> = discount_ym.iter().map(|d| d.val).collect();
            let primal_paths = AggregateReservePaths::from_month_major(
                dual_paths.credited_rates,
                dual_paths.earned_rates,
                primal_disc,
                *discount_source,
                num_scenarios,
                max_months,
            );
            Ok(UlChunkDualRates {
                credited_mm: dual_paths.credited_rates_dual,
                earned_mm: dual_paths.earned_rates_dual,
                discount_ym,
                primal_paths,
            })
        }
        UlGreeksRateSource::Prebuilt(paths) => {
            if paths.num_scenarios != num_scenarios || paths.max_months != max_months {
                return Err("prebuilt paths dimensions do not match config".to_string());
            }
            for slot in chunk.slots.iter().flatten() {
                if matches!(slot, UlSensitivity::KeyRateTenor(_)) {
                    return Err(
                        "KeyRateTenor requires UlGreeksRateSource::AlScenarios (yield curves)"
                            .to_string(),
                    );
                }
            }
            let rate_to_dual =
                |arr: &[f32], include_spread: bool| -> Vec<Dual<f64, GPU_DUAL_LANES>> {
                    arr.iter()
                        .map(|&r_f32| {
                            let r = r_f32 as f64;
                            let dr = (1.0 / 12.0) / (1.0 + r).powi(11);
                            let d = std::array::from_fn(|j| match chunk.slots[j] {
                                Some(UlSensitivity::FullAlRho) => dr,
                                Some(UlSensitivity::CreditingSpread) if include_spread => dr,
                                _ => 0.0,
                            });
                            Dual { val: r, d }
                        })
                        .collect()
                };
            let credited_mm = rate_to_dual(&paths.credited_rates, true);
            let earned_mm = rate_to_dual(&paths.earned_rates, false);
            let disc_scale = match paths.discount_source {
                DiscountPathSource::Vm20Treasury105 => VM20_SR_DISCOUNT_FACTOR,
                _ => 1.0,
            };
            let disc_d = std::array::from_fn(|j| match chunk.slots[j] {
                Some(UlSensitivity::FullAlRho) => disc_scale,
                _ => 0.0,
            });
            let discount_ym = paths
                .discount_rates_annual
                .iter()
                .map(|&val| Dual { val, d: disc_d })
                .collect();
            Ok(UlChunkDualRates {
                credited_mm,
                earned_mm,
                discount_ym,
                primal_paths: (*paths).clone(),
            })
        }
    }
}

/// Build the `[u32; 4]` `lane_kind` and `lane_param` uniform arrays for a chunk.
pub fn chunk_lane_uniforms(chunk: &AdChunk<UlSensitivity>) -> ([u32; 4], [u32; 4]) {
    let mut kind = [UL_LANE_NONE; 4];
    let mut param = [0_u32; 4];
    for j in 0..GPU_DUAL_LANES {
        if let Some(k) = chunk.slots[j] {
            kind[j] = k.lane_kind();
            param[j] = k.lane_param();
        }
    }
    (kind, param)
}

/// Host-only Stage 3 dual GPVAD + CTE fold over a chunk's month-major
/// `Dual<f64, 3>` aggregate NCF matrix (`[max_months × num_scenarios]`).
pub fn fold_ul_chunk_gpvad_cte(
    ncf_mm: &[Dual<f64, GPU_DUAL_LANES>],
    rates: &UlChunkDualRates,
    config: &GpuInnerLoopConfig,
) -> Result<(Dual<f64, GPU_DUAL_LANES>, Vec<f64>, usize, bool), String> {
    let s = config.num_scenarios as usize;
    let m_max = config.max_months as usize;
    let years = AggregateReservePaths::num_years(config.max_months);
    if ncf_mm.len() != m_max * s {
        return Err(format!(
            "dual NCF matrix len {} != max_months({m_max}) * num_scenarios({s})",
            ncf_mm.len()
        ));
    }
    let per_scen: Vec<(Dual<f64, GPU_DUAL_LANES>, bool)> = (0..s)
        .into_par_iter()
        .map(|si| {
            let ncf_s: Vec<Dual<f64, GPU_DUAL_LANES>> =
                (0..m_max).map(|m| ncf_mm[m * s + si]).collect();
            let earn_s: Vec<Dual<f64, GPU_DUAL_LANES>> =
                (0..m_max).map(|m| rates.earned_mm[m * s + si]).collect();
            let disc_s: Vec<Dual<f64, GPU_DUAL_LANES>> =
                (0..years).map(|y| rates.discount_ym[y * s + si]).collect();
            let r = gpvad_scenario_reserve_generic(
                &ncf_s,
                &ScenarioReserveInputsGeneric {
                    basis: config.basis,
                    timing: config.timing,
                    starting_assets: Dual::constant(config.starting_assets.amount),
                    allocated_pimr: Dual::constant(config.allocated_pimr),
                    cash_surrender_value: Dual::constant(config.cash_surrender_value),
                    earned_rate_monthly: &earn_s,
                    discount_rate_annual: &disc_s,
                },
            );
            (r.reserve, r.binding_tie)
        })
        .collect();
    let reserves: Vec<Dual<f64, GPU_DUAL_LANES>> = per_scen.iter().map(|(r, _)| *r).collect();
    let binding_ties = per_scen.iter().filter(|(_, t)| *t).count();
    let primal_reserves: Vec<f64> = reserves.iter().map(|r| r.val).collect();
    let agg = aggregate_cte_dual(&reserves, config.cte_level);
    if !agg.cte.val.is_finite() || agg.cte.d.iter().any(|v| !v.is_finite()) {
        return Err(format!(
            "non-finite UL dual CTE reserve or tangent: {:?}",
            agg.cte
        ));
    }
    Ok((agg.cte, primal_reserves, binding_ties, agg.boundary_tie))
}

/// Compute host-only `DiscountOnlyRho` (`0` device dispatches) from primal
/// month-major NCF `[max_months × num_scenarios]`, earned rates, and annual
/// discount rates `[years × num_scenarios]`.
pub fn compute_ul_discount_only_rho_host(
    primal_ncf_mm: &[f64],
    primal_earned_mm: &[f64],
    primal_disc_ym: &[f64],
    discount_source: DiscountPathSource,
    config: &GpuInnerLoopConfig,
) -> Result<(f64, Vec<f64>, f64, bool, usize), String> {
    let s = config.num_scenarios as usize;
    let m_max = config.max_months as usize;
    let years = AggregateReservePaths::num_years(config.max_months);
    let scale = match discount_source {
        DiscountPathSource::Vm20Treasury105 => VM20_SR_DISCOUNT_FACTOR,
        _ => 1.0,
    };
    let cols = |arr: &[f64], rows: usize| -> Vec<Vec<f64>> {
        (0..s)
            .map(|si| (0..rows).map(|r| arr[r * s + si]).collect())
            .collect()
    };
    let ncf_cols = cols(primal_ncf_mm, m_max);
    let earn_cols = cols(primal_earned_mm, m_max);
    let disc_cols = cols(primal_disc_ym, years);
    let ncf_refs: Vec<&[f64]> = ncf_cols.iter().map(Vec::as_slice).collect();
    let earn_refs: Vec<&[f64]> = earn_cols.iter().map(Vec::as_slice).collect();
    let disc_refs: Vec<&[f64]> = disc_cols.iter().map(Vec::as_slice).collect();
    let (agg, binding_tie_scenarios) = gpvad_discount_only_rho_cte(
        &ncf_refs,
        &earn_refs,
        &disc_refs,
        config.basis,
        config.timing,
        config.starting_assets.amount,
        config.allocated_pimr,
        config.cash_surrender_value,
        scale,
        config.cte_level,
    )?;
    if !agg.cte.val.is_finite() || !agg.cte.d[0].is_finite() {
        return Err(format!("non-finite host DiscountOnlyRho: {:?}", agg.cte));
    }
    let mut scenario_reserves = vec![0.0_f64; s];
    for &(idx, r) in &agg.ranked {
        scenario_reserves[idx] = r.val;
    }
    Ok((
        agg.cte.val,
        scenario_reserves,
        agg.cte.d[0],
        agg.boundary_tie,
        binding_tie_scenarios,
    ))
}

fn shift_scenarios(
    scenarios: &[GeneratedScenario],
    sens: UlSensitivity,
    dh: f64,
) -> Vec<GeneratedScenario> {
    scenarios
        .iter()
        .map(|s| GeneratedScenario {
            scenario_index: s.scenario_index,
            months: s
                .months
                .iter()
                .map(|m| {
                    let mut gm = m.clone();
                    if matches!(sens, UlSensitivity::FullAlRho) {
                        gm.risk_free_rate += dh;
                        for (_, r) in &mut gm.yield_curve {
                            *r += dh;
                        }
                    } else if let UlSensitivity::KeyRateTenor(t) = sens {
                        gm.risk_free_rate += dh * risk_free_key_rate_tent_weight(&m.yield_curve, t);
                        for (tenor, r) in &mut gm.yield_curve {
                            if *tenor == t {
                                *r += dh;
                            }
                        }
                    }
                    gm
                })
                .collect(),
        })
        .collect()
}

/// Owned bumped rate paths and cell tables for central-FD fallback (reused by CPU & GPU paths).
pub(crate) struct BumpedUlCell {
    pub(crate) mort: Vec<f32>,
    pub(crate) lapse: Vec<f32>,
    pub(crate) coi: Vec<f32>,
    pub(crate) chg_pol: Vec<f32>,
    pub(crate) chg_unit: Vec<f32>,
    pub(crate) prem_load: Vec<f32>,
    pub(crate) exp_av: Vec<f32>,
    pub(crate) exp_rate: f64,
}

pub(crate) struct BumpedUlInputs {
    pub(crate) cred_f64: Vec<f64>,
    pub(crate) earn_f64: Vec<f64>,
    pub(crate) disc_f64: Vec<f64>,
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    pub(crate) disc_src: DiscountPathSource,
    pub(crate) cells: Vec<BumpedUlCell>,
}

pub(crate) fn build_bumped_ul_rates_and_cells(
    rate_source: &UlGreeksRateSource<'_>,
    cells: &[GpuCellTableInput<'_>],
    num_scenarios: u32,
    max_months: u32,
    sens: UlSensitivity,
    dh: f64,
) -> Result<BumpedUlInputs, String> {
    let shift_monthly = |arr: &mut [f64]| {
        for r in arr {
            let ann = (1.0 + *r).powi(12) - 1.0 + dh;
            *r = crate::common::det_math::compound_monthly_rate(ann);
        }
    };
    let (cred_f64, earn_f64, disc_f64, disc_src) = match rate_source {
        UlGreeksRateSource::AlScenarios {
            scenarios,
            al_config,
            discount_source,
        } => {
            if let UlSensitivity::KeyRateTenor(t) = sens {
                for (si, sc) in scenarios.iter().enumerate() {
                    let curve = sc
                        .months
                        .first()
                        .map(|m| m.yield_curve.as_slice())
                        .unwrap_or(&[]);
                    validate_key_rate_tenor_on_curve(curve, t)
                        .map_err(|e| format!("scenario {si}: {e}"))?;
                }
            }
            let scens_owned;
            let scens_ref = if matches!(
                sens,
                UlSensitivity::FullAlRho | UlSensitivity::KeyRateTenor(_)
            ) {
                scens_owned = shift_scenarios(scenarios, sens, dh);
                scens_owned.as_slice()
            } else {
                *scenarios
            };
            let res = generate_al_credited_rate_paths_dual_month_major::<1>(
                scens_ref,
                al_config,
                max_months,
                [AlRateLaneShock::None],
                false,
            );
            let mut cred: Vec<f64> = res.credited_rates_dual.iter().map(|d| d.val).collect();
            let earn: Vec<f64> = res.earned_rates_dual.iter().map(|d| d.val).collect();
            if matches!(sens, UlSensitivity::CreditingSpread) {
                shift_monthly(&mut cred);
            }
            let disc = match discount_source {
                DiscountPathSource::Vm20Treasury105 => {
                    vm20_sr_discount_table(scens_ref, max_months)
                }
                DiscountPathSource::NetAssetEarnedRate => {
                    let earn_d: Vec<Dual<f64, GPU_DUAL_LANES>> =
                        earn.iter().copied().map(Dual::constant).collect();
                    naer_discount_table_dual(&earn_d, num_scenarios as usize, max_months as usize)
                        .into_iter()
                        .map(|d| d.val)
                        .collect()
                }
                DiscountPathSource::Flat => {
                    return Err("AlScenarios cannot use Flat discount_source".to_string());
                }
            };
            (cred, earn, disc, *discount_source)
        }
        UlGreeksRateSource::Prebuilt(paths) => {
            let mut cred: Vec<f64> = paths.credited_rates.iter().map(|&r| r as f64).collect();
            let mut earn: Vec<f64> = paths.earned_rates.iter().map(|&e| e as f64).collect();
            let mut disc = paths.discount_rates_annual.clone();
            if matches!(
                sens,
                UlSensitivity::FullAlRho | UlSensitivity::CreditingSpread
            ) {
                shift_monthly(&mut cred);
            }
            if matches!(sens, UlSensitivity::FullAlRho) {
                shift_monthly(&mut earn);
                let scale = match paths.discount_source {
                    DiscountPathSource::Vm20Treasury105 => VM20_SR_DISCOUNT_FACTOR,
                    _ => 1.0,
                };
                for d in &mut disc {
                    *d += dh * scale;
                }
            }
            (cred, earn, disc, paths.discount_source)
        }
    };

    let factor = (1.0 + dh) as f32;
    let scale_if = |sl: &[f32], active: bool| -> Vec<f32> {
        if active {
            sl.iter().map(|&v| v * factor).collect()
        } else {
            sl.to_vec()
        }
    };
    let is_exp = matches!(sens, UlSensitivity::ExpenseScale);
    let owned: Vec<BumpedUlCell> = cells
        .iter()
        .map(|c| {
            let coi_src = if matches!(sens, UlSensitivity::CoiScale) && c.aux.coi_table.is_empty() {
                c.mortality_table
            } else {
                c.aux.coi_table
            };
            BumpedUlCell {
                mort: scale_if(c.mortality_table, matches!(sens, UlSensitivity::Mortality)),
                lapse: scale_if(c.aux.lapse_table, matches!(sens, UlSensitivity::Lapse)),
                coi: scale_if(coi_src, matches!(sens, UlSensitivity::CoiScale)),
                chg_pol: scale_if(c.aux.charge_per_policy_table, is_exp),
                chg_unit: scale_if(c.aux.charge_per_unit_table, is_exp),
                prem_load: scale_if(c.aux.premium_load_table, is_exp),
                exp_av: scale_if(c.aux.expense_rate_av_table, is_exp),
                exp_rate: if is_exp {
                    c.expense_rate_monthly * (1.0 + dh)
                } else {
                    c.expense_rate_monthly
                },
            }
        })
        .collect();
    Ok(BumpedUlInputs {
        cred_f64,
        earn_f64,
        disc_f64,
        disc_src,
        cells: owned,
    })
}

/// Evaluate primal UL block CTE reserve under a single bumped sensitivity `±dh`
/// (shared helper for `DiscontinuityPolicy::FallbackToBumpAndRevalue` and FD tests).
pub fn eval_bumped_ul_reserve_cpu(
    policies: &[UlPolicyInputF64],
    rate_source: &UlGreeksRateSource<'_>,
    cells: &[GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
    sens: UlSensitivity,
    dh: f64,
) -> Result<f64, String> {
    let s_u = config.num_scenarios as usize;
    let m_u = config.max_months as usize;
    let years = AggregateReservePaths::num_years(config.max_months);
    let BumpedUlInputs {
        cred_f64,
        earn_f64,
        disc_f64,
        cells: owned,
        ..
    } = build_bumped_ul_rates_and_cells(
        rate_source,
        cells,
        config.num_scenarios,
        config.max_months,
        sens,
        dh,
    )?;

    let pols_owned: Vec<UlPolicyInputF64>;
    let pols_ref = if matches!(sens, UlSensitivity::ExpenseScale) {
        pols_owned = policies
            .iter()
            .map(|p| {
                let mut q = *p;
                q.expense_per_policy_monthly *= 1.0 + dh;
                q.expense_per_unit_monthly *= 1.0 + dh;
                q.premium_load_pct *= 1.0 + dh;
                q
            })
            .collect();
        pols_owned.as_slice()
    } else {
        policies
    };

    let cell_params: Vec<PairProjectionParams<'_>> = cells
        .iter()
        .zip(owned.iter())
        .map(|(orig, o)| PairProjectionParams {
            mortality_table: &o.mort,
            aux: AuxTableRefs {
                lapse_table: &o.lapse,
                coi_table: &o.coi,
                charge_per_policy_table: &o.chg_pol,
                charge_per_unit_table: &o.chg_unit,
                premium_load_table: &o.prem_load,
                expense_rate_av_table: &o.exp_av,
                ..orig.aux
            },
            corridor_factor: config.corridor_factor,
            coi_discount_rate_monthly: orig.coi_discount_rate_monthly,
            expense_rate_monthly: o.exp_rate,
        })
        .collect();

    let cred_dual: Vec<Dual<f64, GPU_DUAL_LANES>> =
        cred_f64.into_iter().map(Dual::constant).collect();
    let (ncf_mm, _) = project_ul_chunk_cpu_f64(
        pols_ref,
        &cred_dual,
        &cell_params,
        s_u,
        m_u,
        [UL_LANE_NONE; GPU_DUAL_LANES],
        0.0,
    );
    let reserves: Vec<f64> = (0..s_u)
        .into_par_iter()
        .map(|si| {
            let ncf_s: Vec<f64> = (0..m_u).map(|m| ncf_mm[m * s_u + si].val).collect();
            let earn_s: Vec<f64> = (0..m_u).map(|m| earn_f64[m * s_u + si]).collect();
            let disc_s: Vec<f64> = (0..years).map(|y| disc_f64[y * s_u + si]).collect();
            gpvad_scenario_reserve(
                &ncf_s,
                &ScenarioReserveInputs {
                    basis: config.basis,
                    timing: config.timing,
                    starting_assets: config.starting_assets.amount,
                    allocated_pimr: config.allocated_pimr,
                    cash_surrender_value: config.cash_surrender_value,
                    earned_rate_monthly: &earn_s,
                    discount_rate_annual: &disc_s,
                },
            )
            .reserve
        })
        .collect();
    Ok(crate::gpvad::aggregate_cte(&reserves, config.cte_level).cte)
}

/// Deterministic per-scenario parallel CPU projection for one 3-lane UL chunk:
/// each scenario accumulates policies `0..P` sequentially for 0-ULP invariance.
fn project_ul_chunk_cpu_f64(
    policies: &[UlPolicyInputF64],
    credited_mm: &[Dual<f64, GPU_DUAL_LANES>],
    cell_params: &[PairProjectionParams<'_>],
    num_scenarios: usize,
    max_months: usize,
    lane_kind: [u32; GPU_DUAL_LANES],
    proximity_eps: f64,
) -> (Vec<Dual<f64, GPU_DUAL_LANES>>, u64) {
    let per_scen: Vec<(Vec<Dual<f64, GPU_DUAL_LANES>>, u64)> = (0..num_scenarios)
        .into_par_iter()
        .map(|si| {
            let cred_s: Vec<Dual<f64, GPU_DUAL_LANES>> = (0..max_months)
                .map(|m| credited_mm[m * num_scenarios + si])
                .collect();
            let mut ncf_s = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); max_months];
            let mut jumps = 0_u64;
            for pol in policies {
                let cidx = (pol.table_cell_index as usize).min(cell_params.len() - 1);
                if project_pair_ncf_dual_f64_into(
                    pol,
                    &cred_s,
                    &cell_params[cidx],
                    lane_kind,
                    proximity_eps,
                    &mut ncf_s,
                ) {
                    jumps += 1;
                }
            }
            (ncf_s, jumps)
        })
        .collect();
    let jumps: u64 = per_scen.iter().map(|(_, j)| *j).sum();
    let mut ncf_mm = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); max_months * num_scenarios];
    for (si, (col, _)) in per_scen.iter().enumerate() {
        for m in 0..max_months {
            ncf_mm[m * num_scenarios + si] = col[m];
        }
    }
    (ncf_mm, jumps)
}

/// Run chunked CPU `Dual<f64, 3>` UL stochastic reserve & Greeks across all
/// requested sensitivities, with unconditional production cross-chunk primal
/// invariance checking (`REQ-002`), host-only `DiscountOnlyRho` (`REQ-203`),
/// and discontinuity gating (`REQ-204`).
pub fn run_ul_greeks_cpu_multi_cell(
    policies: &[UlPolicyInputF64],
    rate_source: &UlGreeksRateSource<'_>,
    cells: &[GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
    greeks_cfg: &UlGreeksConfig,
) -> Result<UlBlockGreeks, String> {
    config.validate()?;
    if cells.is_empty() {
        return Err("run_ul_greeks_cpu_multi_cell requires at least one cell".to_string());
    }
    let plan = greeks_cfg.chunk_plan()?;
    let s = config.num_scenarios as usize;
    let m_max = config.max_months as usize;

    let cell_params: Vec<PairProjectionParams<'_>> = cells
        .iter()
        .map(|c| PairProjectionParams {
            mortality_table: c.mortality_table,
            aux: c.aux,
            corridor_factor: config.corridor_factor,
            coi_discount_rate_monthly: c.coi_discount_rate_monthly,
            expense_rate_monthly: c.expense_rate_monthly,
        })
        .collect();

    // Host-only-only plan (e.g. only DiscountOnlyRho requested): 0 dual chunks.
    if plan.chunks().is_empty() {
        let dummy = AdChunk {
            chunk_index: 0,
            slots: [None; GPU_DUAL_LANES],
            active_lanes: 0,
            captures_primal: true,
        };
        let rates = build_ul_chunk_dual_rates(
            rate_source,
            &dummy,
            config.num_scenarios,
            config.max_months,
        )?;
        let (ncf_mm, _) = project_ul_chunk_cpu_f64(
            policies,
            &rates.credited_mm,
            &cell_params,
            s,
            m_max,
            [UL_LANE_NONE; GPU_DUAL_LANES],
            0.0,
        );
        let primal_mm: Vec<f64> = ncf_mm.iter().map(|d| d.val).collect();
        let earned_f64: Vec<f64> = rates.earned_mm.iter().map(|d| d.val).collect();
        let disc_f64: Vec<f64> = rates.discount_ym.iter().map(|d| d.val).collect();
        let (block_reserve, scenario_reserves, rho, boundary_tie, binding_tie_scenarios) =
            compute_ul_discount_only_rho_host(
                &primal_mm,
                &earned_f64,
                &disc_f64,
                rates.primal_paths.discount_source,
                config,
            )?;
        let mut sensitivities = BTreeMap::new();
        for &hk in plan.host_only() {
            sensitivities.insert(hk, rho);
        }
        return Ok(UlBlockGreeks {
            block_reserve,
            scenario_reserves,
            sensitivities,
            jump_events: 0,
            binding_tie_scenarios,
            cte_boundary_tie: boundary_tie,
            chunk_count: 0,
            reserve_model_tier: ReserveModelTier::SimplifiedKernel,
            greeks_model_tier: ReserveModelTier::SimplifiedKernel,
            method: GreeksMethod::AdForward,
            accumulation_mode: AccumulationMode::ExactCpuF64,
        });
    }

    let mut acc: AdChunkAccumulator<'_, UlSensitivity, f64> = AdChunkAccumulator::new(&plan);
    let mut scenario_reserves = Vec::new();
    let mut binding_tie_scenarios = 0_usize;
    let mut cte_boundary_tie = false;
    let mut total_jump_events = 0_u64;
    let mut chunk0_host_inputs = None;

    for chunk in plan.chunks() {
        let rates =
            build_ul_chunk_dual_rates(rate_source, chunk, config.num_scenarios, config.max_months)?;
        let (lane_kind_4, _) = chunk_lane_uniforms(chunk);
        let lane_kind = [lane_kind_4[0], lane_kind_4[1], lane_kind_4[2]];
        let (ncf_mm, chunk_jumps) = project_ul_chunk_cpu_f64(
            policies,
            &rates.credited_mm,
            &cell_params,
            s,
            m_max,
            lane_kind,
            greeks_cfg.proximity_eps,
        );
        total_jump_events = if chunk.captures_primal {
            chunk_jumps
        } else {
            total_jump_events.max(chunk_jumps)
        };

        let (cte_dual, sc_res, b_ties, cte_tie) = fold_ul_chunk_gpvad_cte(&ncf_mm, &rates, config)?;
        // Unconditional production primal invariance check (`REQ-002`): 0-ULP on CPU!
        let lane_opts = std::array::from_fn(|j| chunk.slots[j].map(|_| cte_dual.d[j]));
        acc.record_chunk(chunk, cte_dual.val, lane_opts, 0.0, 0.0)?;
        if chunk.captures_primal {
            scenario_reserves = sc_res;
            binding_tie_scenarios = b_ties;
            cte_boundary_tie = cte_tie;
            if !plan.host_only().is_empty() {
                chunk0_host_inputs = Some((
                    ncf_mm.iter().map(|d| d.val).collect::<Vec<_>>(),
                    rates.earned_mm.iter().map(|d| d.val).collect::<Vec<_>>(),
                    rates.discount_ym.iter().map(|d| d.val).collect::<Vec<_>>(),
                    rates.primal_paths.discount_source,
                ));
            }
        }
    }

    if !plan.host_only().is_empty() {
        let (primal_mm, earned_f64, disc_f64, disc_src) =
            chunk0_host_inputs.as_ref().expect("chunk 0 recorded");
        let (_primal_check, _, rho, _, _) =
            compute_ul_discount_only_rho_host(primal_mm, earned_f64, disc_f64, *disc_src, config)?;
        for &hk in plan.host_only() {
            acc.record_host_only(hk, rho)?;
        }
    }

    let (block_reserve_opt, mut sensitivities) = acc.finish()?;
    let block_reserve =
        block_reserve_opt.ok_or_else(|| "missing primal reserve from chunk 0".to_string())?;

    let mut method = GreeksMethod::AdForward;
    if total_jump_events > 0 {
        match greeks_cfg.discontinuity_policy {
            DiscontinuityPolicy::Refuse => {
                return Err(format!(
                    "UL AD Greeks refused: detected {total_jump_events} discontinuous \
                     (policy, scenario) jump event(s) (av<=0 termination or NLG toggle)"
                ));
            }
            DiscontinuityPolicy::FallbackToBumpAndRevalue => {
                let h = greeks_cfg.bump_step;
                for &sens in plan.chunks().iter().flat_map(|c| c.slots.iter().flatten()) {
                    let up =
                        eval_bumped_ul_reserve_cpu(policies, rate_source, cells, config, sens, h)?;
                    let dn =
                        eval_bumped_ul_reserve_cpu(policies, rate_source, cells, config, sens, -h)?;
                    sensitivities.insert(sens, (up - dn) / (2.0 * h));
                }
                method = GreeksMethod::BumpAndRevalueFallback;
            }
        }
    }

    Ok(UlBlockGreeks {
        block_reserve,
        scenario_reserves,
        sensitivities,
        jump_events: total_jump_events,
        binding_tie_scenarios,
        cte_boundary_tie,
        chunk_count: plan.chunks().len(),
        reserve_model_tier: ReserveModelTier::SimplifiedKernel,
        greeks_model_tier: ReserveModelTier::SimplifiedKernel,
        method,
        accumulation_mode: AccumulationMode::ExactCpuF64,
    })
}

/// Result of chunked UL dual monthly NCF evaluation across `K` key-rate tenors
/// (`ceil(K / 3)` passes: `2` passes for 6 tenors vs. `13` bump-and-revalue passes)
/// (`spec/ad-chunking-and-ul-greeks` T-208).
#[derive(Debug, Clone, PartialEq)]
pub struct UlKrdDualNcfResult {
    /// Primal aggregate monthly net cash flows (inflow-positive, len `max_months`).
    pub primal_ncf: Vec<f64>,
    /// Per-tenor tangent monthly net cash flows (`d_ncf[k][m] = ∂(ncf[m]) / ∂y_k`),
    /// ordered to match the input `tenor_credited_tangents` slice.
    pub d_ncf_by_tenor: Vec<Vec<f64>>,
    /// Number of 3-lane chunks executed (`ceil(tenors.len() / 3)`).
    pub chunk_count: usize,
    /// Total jump discontinuity events observed across chunks.
    pub jump_events: u64,
    /// `true` when executed on the GPU shader (`KernelId::UlStandardGreeks`).
    pub used_gpu: bool,
}

/// Evaluate chunked CPU `Dual<f64, 3>` aggregate monthly NCFs and key-rate
/// crediting tangents for a curve-coupled UL block (`T-208`).
///
/// Each entry in `tenor_credited_tangents` is `(tenor_months, ∂r_cred_monthly / ∂y_tenor)`.
/// Enforces unconditional production cross-chunk primal invariance (`REQ-002`)
/// and reports `jump_events` so callers can trigger `DiscontinuityPolicy`.
pub fn run_ul_krd_dual_ncf_cpu(
    policies: &[UlPolicyInputF64],
    cells: &[GpuCellTableInput<'_>],
    max_months: u32,
    corridor_factor: f64,
    credited_rate_monthly_base: f64,
    tenor_credited_tangents: &[(u32, f64)],
    proximity_eps: f64,
) -> Result<UlKrdDualNcfResult, String> {
    if cells.is_empty() {
        return Err("run_ul_krd_dual_ncf_cpu requires at least one cell".to_string());
    }
    if max_months == 0 || tenor_credited_tangents.is_empty() {
        return Err("run_ul_krd_dual_ncf_cpu requires max_months > 0 and >= 1 tenor".to_string());
    }
    let keys: Vec<UlSensitivity> = tenor_credited_tangents
        .iter()
        .map(|&(t, _)| UlSensitivity::KeyRateTenor(t))
        .collect();
    let plan = AdChunkPlan::new(&keys, |_| false)?;
    let tangent_by_tenor: BTreeMap<u32, f64> = tenor_credited_tangents.iter().copied().collect();
    let m_max = max_months as usize;
    let cell_params: Vec<PairProjectionParams<'_>> = cells
        .iter()
        .map(|c| PairProjectionParams {
            mortality_table: c.mortality_table,
            aux: c.aux,
            corridor_factor,
            coi_discount_rate_monthly: c.coi_discount_rate_monthly,
            expense_rate_monthly: c.expense_rate_monthly,
        })
        .collect();

    let mut primal_ncf: Option<Vec<f64>> = None;
    let mut primal_sum_ref: Option<f64> = None;
    let mut d_by_tenor: BTreeMap<u32, Vec<f64>> = BTreeMap::new();
    let mut total_jumps = 0_u64;

    for chunk in plan.chunks() {
        let mut d_lane = [0.0_f64; GPU_DUAL_LANES];
        for (dst, slot) in d_lane.iter_mut().zip(chunk.slots.iter()) {
            if let Some(UlSensitivity::KeyRateTenor(t)) = *slot {
                *dst = tangent_by_tenor[&t];
            }
        }
        let credited_mm = vec![
            Dual {
                val: credited_rate_monthly_base,
                d: d_lane,
            };
            m_max
        ];
        let (ncf_mm, chunk_jumps) = project_ul_chunk_cpu_f64(
            policies,
            &credited_mm,
            &cell_params,
            1,
            m_max,
            [UL_LANE_NONE; GPU_DUAL_LANES],
            proximity_eps,
        );
        total_jumps = if chunk.captures_primal {
            chunk_jumps
        } else {
            total_jumps.max(chunk_jumps)
        };
        let chunk_primal: Vec<f64> = ncf_mm.iter().map(|d| d.val).collect();
        let chunk_sum: f64 = chunk_primal.iter().sum();
        if let Some(ref_sum) = primal_sum_ref {
            crate::ad::verify_chunk_primal_invariance(
                chunk.chunk_index,
                ref_sum,
                chunk_sum,
                0.0,
                0.0,
            )?;
        } else {
            primal_sum_ref = Some(chunk_sum);
            primal_ncf = Some(chunk_primal);
        }
        for j in 0..GPU_DUAL_LANES {
            if let Some(UlSensitivity::KeyRateTenor(t)) = chunk.slots[j] {
                d_by_tenor.insert(t, ncf_mm.iter().map(|d| d.d[j]).collect());
            }
        }
    }

    let d_ncf_by_tenor = tenor_credited_tangents
        .iter()
        .map(|&(t, _)| {
            d_by_tenor
                .remove(&t)
                .ok_or_else(|| format!("missing KRD dual NCF for tenor {t}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(UlKrdDualNcfResult {
        primal_ncf: primal_ncf.unwrap_or_default(),
        d_ncf_by_tenor,
        chunk_count: plan.chunks().len(),
        jump_events: total_jumps,
        used_gpu: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::al_rate_paths::{CreditedRateStrategyType, RollForwardPortfolio};
    use crate::gpvad::{CashFlowTiming, RegulatoryBasis, StartingAssets};
    use crate::scenario::GeneratedMonth;

    fn test_scenarios(num_scenarios: u32, months: u32) -> Vec<GeneratedScenario> {
        (0..num_scenarios)
            .map(|s| GeneratedScenario {
                scenario_index: s,
                months: (0..months)
                    .map(|m| {
                        let base = 0.030 + 0.004 * (s as f64) + 0.002 * ((m as f64) * 0.17).sin();
                        let slope = 0.014 + 0.002 * ((s as f64) - 1.5);
                        GeneratedMonth {
                            month: m,
                            risk_free_rate: base,
                            credit_spread: 0.014,
                            yield_curve: vec![
                                (3, base),
                                (12, base + 0.18 * slope),
                                (24, base + 0.36 * slope),
                                (60, base + 0.68 * slope),
                                (120, base + 0.88 * slope),
                                (360, base + slope),
                            ],
                            equity_return: None,
                            asset_class_returns: None,
                            factor_values: [base, slope, 0.0],
                            derived: Vec::new(),
                        }
                    })
                    .collect(),
            })
            .collect()
    }

    fn test_al_config() -> AlRatePathConfig {
        AlRatePathConfig {
            portfolio: RollForwardPortfolio {
                total_par: 8_000_000.0,
                weighted_avg_coupon: 0.048,
                weighted_avg_maturity: 84.0,
                cash: 400_000.0,
                mbs_fraction: 0.20,
                credit_spread: 0.012,
                cash_target_fraction: 0.04,
            },
            credited_rate_strategy: CreditedRateStrategyType::RollingAverage { window: 6 },
            estimated_net_cash_flow: 30_000.0,
            runoff_factor: 0.995,
        }
    }

    fn smooth_ul_policies(banded: bool) -> Vec<UlPolicyInputF64> {
        (0..4)
            .map(|i| UlPolicyInputF64 {
                account_value: 45_000.0 + 12_000.0 * (i as f64),
                face_amount: 250_000.0 + 50_000.0 * (i as f64),
                premium_monthly: 420.0 + 60.0 * (i as f64),
                attained_age_months: 480 + i * 36,
                remaining_months: 60,
                policy_month: 24 + i * 6,
                weight: 1.0,
                expense_per_policy_monthly: 8.5,
                expense_per_unit_monthly: 0.15,
                premium_load_pct: 0.05,
                guaranteed_rate_monthly: if i == 0 { 0.0015 } else { 0.001 },
                crediting_spread_monthly: 0.0008,
                db_option: if banded && i % 2 == 1 { 1 } else { 0 },
                ..UlPolicyInputF64::default()
            })
            .collect()
    }

    #[test]
    fn ul_greeks_uniform_size_and_duplicate_rejection_and_serde() {
        assert_eq!(std::mem::size_of::<UlGreeksUniformParams>(), 64);
        let bad = UlGreeksConfig {
            enabled: true,
            sensitivities: vec![UlSensitivity::Mortality, UlSensitivity::Mortality],
            ..Default::default()
        };
        assert!(bad.chunk_plan().is_err());

        let mut map = BTreeMap::new();
        map.insert(UlSensitivity::DiscountOnlyRho, -123.4);
        map.insert(UlSensitivity::KeyRateTenor(60), -45.6);
        let blk = UlBlockGreeks {
            block_reserve: 1000.0,
            scenario_reserves: vec![1000.0],
            sensitivities: map,
            jump_events: 0,
            binding_tie_scenarios: 0,
            cte_boundary_tie: false,
            chunk_count: 1,
            reserve_model_tier: ReserveModelTier::SimplifiedKernel,
            greeks_model_tier: ReserveModelTier::SimplifiedKernel,
            method: GreeksMethod::AdForward,
            accumulation_mode: AccumulationMode::ExactCpuF64,
        };
        let json = serde_json::to_string(&blk).unwrap();
        let parsed: UlBlockGreeks = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, blk);
    }

    #[test]
    fn ul_standard_and_banded_all_sensitivities_match_central_fd_and_krd_unity() {
        let scenarios = test_scenarios(6, 60);
        let al_cfg = test_al_config();
        let mort: Vec<f32> = (0..1440)
            .map(|a| (0.0001 + 0.0000015 * (a as f32)).min(0.05))
            .collect();
        let lapse: Vec<f32> = vec![0.004; 120];
        let sc: Vec<f32> = (0..120)
            .map(|m| (0.08 - 0.0006 * (m as f32)).max(0.0))
            .collect();
        let coi: Vec<f32> = (0..1440)
            .map(|a| (0.00014 + 0.000002 * (a as f32)).min(0.06))
            .collect();
        let banded_coi: Vec<f32> = vec![150_000.0, 1.15, 300_000.0, 1.0, 1e9, 0.85];

        for banded in [false, true] {
            let policies = smooth_ul_policies(banded);
            let cell = GpuCellTableInput {
                mortality_table: &mort,
                aux: AuxTableRefs {
                    lapse_table: &lapse,
                    surrender_charge_table: &sc,
                    coi_table: if banded { &coi } else { &[] },
                    banded_coi_table: if banded { &banded_coi } else { &[] },
                    ..AuxTableRefs::default()
                },
                coi_discount_rate_monthly: 0.0025,
                expense_rate_monthly: 0.0004,
            };
            let cfg = GpuInnerLoopConfig {
                num_scenarios: 6,
                max_months: 60,
                corridor_factor: 1.5,
                cte_level: 0.70,
                basis: RegulatoryBasis::Vm20,
                timing: CashFlowTiming::BeginningOfMonth,
                starting_assets: StartingAssets::explicit(120_000.0),
                ..GpuInnerLoopConfig::default()
            };
            let all_sens = vec![
                UlSensitivity::DiscountOnlyRho,
                UlSensitivity::FullAlRho,
                UlSensitivity::CreditingSpread,
                UlSensitivity::Mortality,
                UlSensitivity::Lapse,
                UlSensitivity::CoiScale,
                UlSensitivity::ExpenseScale,
                UlSensitivity::KeyRateTenor(3),
                UlSensitivity::KeyRateTenor(12),
                UlSensitivity::KeyRateTenor(24),
                UlSensitivity::KeyRateTenor(60),
                UlSensitivity::KeyRateTenor(120),
                UlSensitivity::KeyRateTenor(360),
            ];
            let gcfg = UlGreeksConfig {
                enabled: true,
                sensitivities: all_sens.clone(),
                ..Default::default()
            };
            let rate_src = UlGreeksRateSource::AlScenarios {
                scenarios: &scenarios,
                al_config: &al_cfg,
                discount_source: DiscountPathSource::Vm20Treasury105,
            };
            let out = run_ul_greeks_cpu_multi_cell(&policies, &rate_src, &[cell], &cfg, &gcfg)
                .expect("smooth UL AD Greeks must succeed");
            assert_eq!(out.jump_events, 0, "smooth block must have 0 jump events");
            assert_eq!(out.method, GreeksMethod::AdForward);
            assert_eq!(out.chunk_count, 4); // 12 device sensitivities -> 4 chunks; DiscountOnlyRho host-only

            // 0-ULP primal parity vs primal CPU runner.
            let primal_res = eval_bumped_ul_reserve_cpu(
                &policies,
                &rate_src,
                &[cell],
                &cfg,
                UlSensitivity::Mortality,
                0.0,
            )
            .unwrap();
            assert_eq!(
                out.block_reserve.to_bits(),
                primal_res.to_bits(),
                "banded={banded}: AD primal must match primal CPU 0-ULP"
            );

            // Central-FD parity (< 1e-4; use h = 1e-3 for f32-stored tables so f32
            // rounding noise eps_f32/(2h) ~ 3e-5 << 1e-4, and h = 1e-5 for f64 rates).
            for &sens in &all_sens {
                if sens.is_host_only() {
                    continue;
                }
                let h = if sens.is_rate_path() { 1e-5 } else { 1e-3 };
                let up = eval_bumped_ul_reserve_cpu(&policies, &rate_src, &[cell], &cfg, sens, h)
                    .unwrap();
                let dn = eval_bumped_ul_reserve_cpu(&policies, &rate_src, &[cell], &cfg, sens, -h)
                    .unwrap();
                let fd = (up - dn) / (2.0 * h);
                let ad = out.sensitivities[&sens];
                assert!(
                    (ad - fd).abs() <= 1e-4 * fd.abs().max(1.0),
                    "banded={banded} {sens:?}: ad={ad} vs fd={fd}"
                );
            }

            // Host-only DiscountOnlyRho plan (`chunk_count == 0`, 0-ULP identical).
            let host_only = run_ul_greeks_cpu_multi_cell(
                &policies,
                &rate_src,
                &[cell],
                &cfg,
                &UlGreeksConfig {
                    enabled: true,
                    sensitivities: vec![UlSensitivity::DiscountOnlyRho],
                    ..Default::default()
                },
            )
            .expect("host-only DiscountOnlyRho must succeed");
            assert_eq!(host_only.chunk_count, 0);
            assert_eq!(
                host_only.block_reserve.to_bits(),
                out.block_reserve.to_bits()
            );
            assert_eq!(
                host_only.sensitivities[&UlSensitivity::DiscountOnlyRho].to_bits(),
                out.sensitivities[&UlSensitivity::DiscountOnlyRho].to_bits()
            );

            // 6-tenor key-rate partition of unity == FullAlRho (< 1e-10).
            let krd_sum: f64 = [3, 12, 24, 60, 120, 360]
                .iter()
                .map(|&t| out.sensitivities[&UlSensitivity::KeyRateTenor(t)])
                .sum();
            let full_rho = out.sensitivities[&UlSensitivity::FullAlRho];
            assert!(
                (krd_sum - full_rho).abs() <= 1e-10 * full_rho.abs().max(1.0),
                "banded={banded}: KRD sum {krd_sum} != FullAlRho {full_rho}"
            );
        }
    }

    #[test]
    fn thinly_funded_gul_cliff_triggers_discontinuity_fallback_and_refusal() {
        let scenarios = test_scenarios(4, 48);
        let al_cfg = test_al_config();
        let mort: Vec<f32> = vec![0.0025; 1440];
        let lapse: Vec<f32> = vec![0.015; 120];
        let coi: Vec<f32> = vec![0.0025; 1440];
        let cell = GpuCellTableInput {
            mortality_table: &mort,
            aux: AuxTableRefs {
                lapse_table: &lapse,
                coi_table: &coi,
                ..AuxTableRefs::default()
            },
            coi_discount_rate_monthly: 0.0,
            expense_rate_monthly: 0.001,
        };
        // Thinly funded shadow-account GUL where shadow_av exhausts mid-horizon (nlg_active flips
        // true -> false) AND av <= 0 triggers immediate policy termination cliff.
        let gul = vec![UlPolicyInputF64 {
            account_value: 1_200.0,
            face_amount: 300_000.0,
            premium_monthly: 180.0,
            attained_age_months: 720,
            remaining_months: 48,
            policy_month: 12,
            weight: 1.0,
            has_nlg: 1,
            shadow_av: 2_500.0,
            shadow_rate_monthly: 0.002,
            expense_per_policy_monthly: 25.0,
            ..UlPolicyInputF64::default()
        }];
        let cfg = GpuInnerLoopConfig {
            num_scenarios: 4,
            max_months: 48,
            corridor_factor: 1.2,
            cte_level: 0.70,
            basis: RegulatoryBasis::Vm20,
            timing: CashFlowTiming::BeginningOfMonth,
            starting_assets: StartingAssets::explicit(5_000.0),
            ..GpuInnerLoopConfig::default()
        };
        let rate_src = UlGreeksRateSource::AlScenarios {
            scenarios: &scenarios,
            al_config: &al_cfg,
            discount_source: DiscountPathSource::Vm20Treasury105,
        };

        // 1. DiscontinuityPolicy::Refuse must fail loudly when jump_events > 0.
        let refuse_cfg = UlGreeksConfig {
            enabled: true,
            sensitivities: vec![UlSensitivity::Mortality, UlSensitivity::CoiScale],
            discontinuity_policy: DiscontinuityPolicy::Refuse,
            ..Default::default()
        };
        let err = run_ul_greeks_cpu_multi_cell(&gul, &rate_src, &[cell], &cfg, &refuse_cfg)
            .expect_err("Refuse policy must fail on GUL termination cliff");
        assert!(err.contains("discontinuous"), "unexpected err: {err}");

        // 2. DiscontinuityPolicy::FallbackToBumpAndRevalue using default `bump_step = 1e-3`
        //    must trigger and match an independent primal projection shock (not calling the
        //    same fallback helper).
        let fb_cfg = UlGreeksConfig {
            enabled: true,
            sensitivities: vec![
                UlSensitivity::DiscountOnlyRho,
                UlSensitivity::Mortality,
                UlSensitivity::CoiScale,
            ],
            discontinuity_policy: DiscontinuityPolicy::FallbackToBumpAndRevalue,
            ..Default::default()
        };
        assert_eq!(fb_cfg.bump_step, DEFAULT_UL_BUMP_STEP);
        assert_eq!(fb_cfg.proximity_eps, DEFAULT_UL_PROXIMITY_EPS);
        let out = run_ul_greeks_cpu_multi_cell(&gul, &rate_src, &[cell], &cfg, &fb_cfg)
            .expect("FallbackToBumpAndRevalue must succeed on GUL cliff");
        assert!(out.jump_events > 0, "expected jump_events > 0 on GUL cliff");
        assert_eq!(out.method, GreeksMethod::BumpAndRevalueFallback);

        // Independent primal evaluation via `generated_kernel::project_pair_ncf_f64_into`
        // + `gpvad_scenario_reserve` + `aggregate_cte` at ±DEFAULT_UL_BUMP_STEP.
        let h = DEFAULT_UL_BUMP_STEP;
        let primal_paths = generate_al_credited_rate_paths_dual_month_major::<1>(
            &scenarios,
            &al_cfg,
            cfg.max_months,
            [AlRateLaneShock::None],
            false,
        );
        let disc_tbl = vm20_sr_discount_table(&scenarios, cfg.max_months);
        let eval_independent_mort_or_coi = |sens: UlSensitivity, dh: f64| -> f64 {
            let mut m_tbl = mort.clone();
            let mut c_tbl = coi.clone();
            match sens {
                UlSensitivity::Mortality => {
                    for v in &mut m_tbl {
                        *v = ((*v as f64) * (1.0 + dh)) as f32;
                    }
                }
                UlSensitivity::CoiScale => {
                    for v in &mut c_tbl {
                        *v = ((*v as f64) * (1.0 + dh)) as f32;
                    }
                }
                _ => unreachable!(),
            }
            let s_n = cfg.num_scenarios as usize;
            let m_n = cfg.max_months as usize;
            let yrs = AggregateReservePaths::num_years(cfg.max_months);
            let mut sc_res = Vec::with_capacity(s_n);
            for si in 0..s_n {
                let cred: Vec<f32> = (0..m_n)
                    .map(|m| primal_paths.credited_rates[m * s_n + si])
                    .collect();
                let earn: Vec<f64> = (0..m_n)
                    .map(|m| primal_paths.earned_rates_dual[m * s_n + si].val)
                    .collect();
                let disc: Vec<f64> = (0..yrs).map(|y| disc_tbl[y * s_n + si]).collect();
                let mut ncf = vec![0.0_f64; m_n];
                let params = PairProjectionParams {
                    mortality_table: &m_tbl,
                    aux: AuxTableRefs {
                        lapse_table: &lapse,
                        coi_table: &c_tbl,
                        ..AuxTableRefs::default()
                    },
                    corridor_factor: cfg.corridor_factor,
                    coi_discount_rate_monthly: cell.coi_discount_rate_monthly,
                    expense_rate_monthly: cell.expense_rate_monthly,
                };
                crate::gpu::generated_kernel::project_pair_ncf_f64_into(
                    &gul[0], &cred, &params, &mut ncf,
                );
                sc_res.push(
                    gpvad_scenario_reserve(
                        &ncf,
                        &ScenarioReserveInputs {
                            basis: cfg.basis,
                            timing: cfg.timing,
                            starting_assets: cfg.starting_assets.amount,
                            allocated_pimr: cfg.allocated_pimr,
                            cash_surrender_value: cfg.cash_surrender_value,
                            earned_rate_monthly: &earn,
                            discount_rate_annual: &disc,
                        },
                    )
                    .reserve,
                );
            }
            crate::gpvad::aggregate_cte(&sc_res, cfg.cte_level).cte
        };
        for sens in [UlSensitivity::Mortality, UlSensitivity::CoiScale] {
            let up = eval_independent_mort_or_coi(sens, h);
            let dn = eval_independent_mort_or_coi(sens, -h);
            let fd = (up - dn) / (2.0 * h);
            assert!(
                (out.sensitivities[&sens] - fd).abs() < 1e-4 * fd.abs().max(1.0),
                "cliff fallback {sens:?}: got={} vs independent primal FD={fd}",
                out.sensitivities[&sens]
            );
        }
    }

    #[test]
    fn default_proximity_guard_banded_coi_jump_host_binding_ties_and_non_node_krd_validation() {
        let scenarios = test_scenarios(4, 36);
        let al_cfg = test_al_config();
        let mort: Vec<f32> = vec![0.0004; 1440];
        let lapse: Vec<f32> = vec![0.0025; 120];
        let coi: Vec<f32> = vec![0.40; 120];
        let banded_coi: Vec<f32> = vec![150_000.0, 1.15, 300_000.0, 1.0, 1e9, 0.85];
        let cfg = GpuInnerLoopConfig {
            num_scenarios: 4,
            max_months: 36,
            corridor_factor: 1.5,
            cte_level: 0.70,
            basis: RegulatoryBasis::Vm20,
            timing: CashFlowTiming::BeginningOfMonth,
            starting_assets: StartingAssets::explicit(50_000.0),
            ..GpuInnerLoopConfig::default()
        };
        let rate_src = UlGreeksRateSource::AlScenarios {
            scenarios: &scenarios,
            al_config: &al_cfg,
            discount_source: DiscountPathSource::Vm20Treasury105,
        };

        // 1. Default `proximity_eps = 1e-3` catches a policy whose AV bottoms strictly
        //    above 0 (`0 < min_av <= 0.001 * face_amount`) without lapsing on the base path.
        let base_cell = GpuCellTableInput {
            mortality_table: &mort,
            aux: AuxTableRefs {
                lapse_table: &lapse,
                ..AuxTableRefs::default()
            },
            coi_discount_rate_monthly: 0.0,
            expense_rate_monthly: 0.0,
        };
        // av = 100 on face = 300_000 (prox_band = 300): stays positive with prem = 150
        // and ~120/mo COI, yet bottoms strictly above 0 inside the `1e-3 * face` band.
        let near_zero_pol = vec![UlPolicyInputF64 {
            account_value: 100.0,
            face_amount: 300_000.0,
            premium_monthly: 150.0,
            attained_age_months: 420,
            remaining_months: 36,
            policy_month: 12,
            weight: 1.0,
            ..UlPolicyInputF64::default()
        }];
        let with_default_prox = run_ul_greeks_cpu_multi_cell(
            &near_zero_pol,
            &rate_src,
            &[base_cell],
            &cfg,
            &UlGreeksConfig {
                enabled: true,
                sensitivities: vec![UlSensitivity::Mortality],
                discontinuity_policy: DiscontinuityPolicy::Refuse,
                ..Default::default()
            },
        );
        assert!(
            with_default_prox.is_err(),
            "default proximity_eps=1e-3 must catch near-zero AV policy without base-path lapse"
        );
        let with_zero_prox = run_ul_greeks_cpu_multi_cell(
            &near_zero_pol,
            &rate_src,
            &[base_cell],
            &cfg,
            &UlGreeksConfig {
                enabled: true,
                sensitivities: vec![UlSensitivity::Mortality],
                discontinuity_policy: DiscontinuityPolicy::Refuse,
                proximity_eps: 0.0,
                ..Default::default()
            },
        )
        .expect("explicit proximity_eps=0.0 allows non-terminating near-zero AV");
        assert_eq!(with_zero_prox.jump_events, 0);

        // 2. Banded-COI band switch (`nar` crosses 300_000 mid-horizon) triggers `jump_events > 0`
        //    even when `proximity_eps = 0.0`.
        let banded_cell = GpuCellTableInput {
            mortality_table: &mort,
            aux: AuxTableRefs {
                lapse_table: &lapse,
                coi_table: &coi,
                banded_coi_table: &banded_coi,
                ..AuxTableRefs::default()
            },
            coi_discount_rate_monthly: 0.0025,
            expense_rate_monthly: 0.0,
        };
        let crossing_pol = vec![UlPolicyInputF64 {
            account_value: 105_000.0,
            face_amount: 410_000.0, // initial NAR ≈ 305_000 (>300K), grows AV so NAR crosses <300K
            premium_monthly: 1_500.0,
            attained_age_months: 480,
            remaining_months: 36,
            policy_month: 24,
            weight: 1.0,
            ..UlPolicyInputF64::default()
        }];
        let banded_err = run_ul_greeks_cpu_multi_cell(
            &crossing_pol,
            &rate_src,
            &[banded_cell],
            &cfg,
            &UlGreeksConfig {
                enabled: true,
                sensitivities: vec![UlSensitivity::CoiScale],
                discontinuity_policy: DiscontinuityPolicy::Refuse,
                proximity_eps: 0.0,
                ..Default::default()
            },
        )
        .expect_err("banded-COI band switch must trigger discontinuity refusal");
        assert!(banded_err.contains("discontinuous"), "err={banded_err}");

        // 3. Non-node `KeyRateTenor(84)` on `[3, 12, 24, 60, 120, 360]` must fail loudly
        //    instead of silently returning 0.0.
        let non_node_err = run_ul_greeks_cpu_multi_cell(
            &near_zero_pol,
            &rate_src,
            &[base_cell],
            &cfg,
            &UlGreeksConfig {
                enabled: true,
                sensitivities: vec![UlSensitivity::KeyRateTenor(84)],
                proximity_eps: 0.0,
                ..Default::default()
            },
        )
        .expect_err("non-node KeyRateTenor(84) must fail loudly");
        assert!(non_node_err.contains("not a node"), "err={non_node_err}");
        assert!(
            crate::gpu::al_rate_paths::try_curve_key_rate_tent_weight(
                &scenarios[0].months[0].yield_curve,
                84,
                60.0
            )
            .is_err()
        );

        // 4. Host-only `DiscountOnlyRho` propagates `binding_tie_scenarios` instead of
        //    hardcoding 0 (a zero-weight / zero-NCF policy ties at every month).
        let zero_pol = vec![UlPolicyInputF64 {
            account_value: 10_000.0,
            face_amount: 100_000.0,
            remaining_months: 36,
            policy_month: 12,
            weight: 0.0,
            ..UlPolicyInputF64::default()
        }];
        let zero_cfg = GpuInnerLoopConfig {
            starting_assets: StartingAssets::explicit(0.0),
            ..cfg.clone()
        };
        let host_only = run_ul_greeks_cpu_multi_cell(
            &zero_pol,
            &rate_src,
            &[base_cell],
            &zero_cfg,
            &UlGreeksConfig {
                enabled: true,
                sensitivities: vec![UlSensitivity::DiscountOnlyRho],
                ..Default::default()
            },
        )
        .expect("host-only DiscountOnlyRho");
        assert_eq!(host_only.chunk_count, 0);
        assert_eq!(
            host_only.binding_tie_scenarios, cfg.num_scenarios as usize,
            "host-only DiscountOnlyRho must report actual binding_tie_scenarios, not hardcoded 0"
        );
    }
}
