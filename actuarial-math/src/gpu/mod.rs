//! GPU-accelerated stochastic inner-loop reserves on the **aggregate
//! contract** (`spec/aggregate-gpvad-reserve` PR-2, `#446` D5/D6).
//!
//! Uses wgpu compute shaders to project thousands of (policy, scenario)
//! pairs in parallel. Each workgroup reduces 256 policies in `var<workgroup>`
//! shared memory and folds tiles into `[months × tiles × scenarios]` `f32`
//! storage with VRAM-only Neumaier compensation (`AccumulationMode::GpuWorkgroupF32Neumaier`,
//! zero global atomics); the reserve is host-side `f64` math on that matrix
//! (`crate::gpvad`).
//!
//! # Feature gate
//!
//! The wgpu path needs the `gpu` feature:
//! ```toml
//! actuarial-math = { path = "../actuarial-math", features = ["gpu"] }
//! ```
//! The types, the f64 reference ([`aggregate::run_aggregate_reserve_cpu`])
//! and the device simulation are always available.
//!
//! # Architecture
//!
//! ```text
//! CPU: pack PolicyInput[] (+ inforce weight) + month-major credited rates
//!      + mortality_table[] + aux/cell tables; select tile count & chunk plan
//!      against device storage/workgroup limits
//!   ↓ per chunk: upload, zero [months × tiles × scenarios] f32 agg_ncf + agg_comp
//! GPU: 256-wide workgroups, each thread projects one (policy, scenario)
//!   ↓ inner-loop AV rollforward with the scenario's credited rate
//!   ↓ signed monthly net cash flow (premium − benefits) × weight
//!   ↓ shared-memory tree reduction → Neumaier fold into agg_ncf[(m·T + tile)·S + s]
//! CPU: read back f32 tiles (aborting on any non-finite value), sum tiles in f64
//!      with Neumaier compensation into ncf[m][s]; per scenario: roll starting
//!      assets forward at the earned rate, GPVAD at the prescribed discount path;
//!      one CTE over scenarios; AV pro-rata allocation back to policies
//! ```
//!
//! Device accumulation is non-associative in `f32` across policy orderings,
//! chunk boundaries, and tile counts; invariance is bounded by
//! [`GPU_F32_BATCHING_REL_TOL`] (`1e-5`) and [`GPU_F32_BATCHING_ABS_FLOOR`]
//! (`$0.01`), analyzed for cancelling cells in [`aggregate`]. The CPU reference
//! ([`aggregate::run_aggregate_reserve_cpu`]) accumulates in compensated `f64`
//! (`AccumulationMode::ExactCpuF64`).

#[cfg(feature = "gpu")]
mod compute;
#[cfg(feature = "gpu")]
mod ul_compute;
#[cfg(feature = "gpu")]
mod va_compute;
#[cfg(feature = "gpu")]
mod wgpu_helpers;

#[cfg(feature = "gpu")]
pub use compute::*;
#[cfg(feature = "gpu")]
pub use ul_compute::{run_ul_greeks_gpu_multi_cell, run_ul_krd_dual_ncf_gpu};
#[cfg(feature = "gpu")]
pub use va_compute::{
    GpuVaScenarioBuffer, run_va_nested_gpu, run_va_nested_gpu_grouped,
    run_va_nested_gpu_grouped_with_digest, run_va_nested_greeks_gpu_grouped,
    run_va_nested_greeks_gpu_grouped_with_digest, upload_va_scenario_buffer_gpu,
    upload_va_scenario_buffer_gpu_with_digest,
};

#[cfg(not(feature = "gpu"))]
/// Stub GPU-resident VA scenario buffer handle when compiled without `--features gpu`.
pub struct GpuVaScenarioBuffer {
    _private: (),
}

/// Borrowed slice of VA policies and opening states belonging to one logical
/// block in a fused multi-block [`run_va_nested_grouped`] GPU dispatch.
#[derive(Clone, Copy)]
pub struct VaPolicyGroup<'a> {
    pub policies: &'a [VaPolicyF64],
    pub openings: &'a [VaPathStateF64],
}

pub mod aggregate;
pub mod al_rate_paths;
pub mod dual_wgsl;
#[rustfmt::skip]
pub mod generated_iul_kernel;
#[rustfmt::skip]
pub mod generated_kernel;
#[rustfmt::skip]
pub mod generated_rila_kernel;
#[rustfmt::skip]
pub mod generated_schema;
#[rustfmt::skip]
pub mod generated_ul_greeks_kernel;
#[rustfmt::skip]
pub mod generated_va_greeks_kernel;
#[rustfmt::skip]
pub mod generated_va_kernel;
pub mod ir;
pub mod iul_kernel_ir;
pub mod kernel_ir;
pub mod mechanics;
pub mod registry;
pub mod rila_kernel_ir;
pub mod schema;
pub mod ul_greeks;
pub mod va_greeks;
pub mod va_kernel_ir;
pub mod va_nested;
pub use aggregate::{
    AggregateReserveOutcome, AggregateReservePaths, ChunkPlan, DEFAULT_NUM_TILES,
    GPU_F32_BATCHING_ABS_FLOOR, GPU_F32_BATCHING_REL_TOL, GpuNcfResult, PairCashFlows,
    WORKGROUP_SIZE, account_value_weights, accumulate_device_readback_f32,
    aggregate_reserve_from_ncf, allocate_by_account_value, choose_num_tiles_and_plan,
    choose_num_tiles_and_plan_for_stride, deterministic_reserve_seed, naer_discount_table,
    run_aggregate_ncf_cpu, run_aggregate_ncf_cpu_f64, run_aggregate_ncf_cpu_f64_multi_cell,
    run_aggregate_ncf_cpu_multi_cell, run_aggregate_reserve_cpu, run_aggregate_reserve_cpu_f64,
    simulate_device_accumulation_f32, vm20_sr_discount_table, vm20_sr_discount_table_from_refs,
};
pub use al_rate_paths::{
    AlRateLaneShock, AlRatePathConfig, AlRatePathDualResult, AlRatePathResult,
    CreditedRateStrategyType, RollForwardPortfolio, ScenarioAssetDiagnostics,
    curve_key_rate_tent_weight, generate_al_credited_rate_paths_dual,
    generate_al_credited_rate_paths_dual_month_major, generate_al_credited_rate_paths_month_major,
    risk_free_key_rate_tent_weight, try_curve_key_rate_tent_weight,
    validate_key_rate_tenor_on_curve,
};
pub use generated_schema::{
    AuxTableOffsets, AuxTableRefs, AuxTableSet, GpuCellTableInput, GpuCellTables, GpuParams,
    GpuPolicyInput, PolicyInputRef, UL_SCHEMA_FINGERPRINT, UlAuxTable, UlPolicyField,
    UlPolicyInputF64, pack_multi_cell_tables,
};
pub use iul_kernel_ir::{
    IUL_FLAG_CHARGE_PRO_RATA, IUL_FLAG_CREDIT_BEFORE_COI, IUL_FLAG_DB_INCREASING,
    IUL_FLAG_ELIGIBLE_AVG_MONTHLY, IUL_FLAG_MATURES_AT_HORIZON, IUL_MAX_TERM_MONTHS,
    IUL_WORKGROUP_SIZE, IulGpuPolicy, IulParams, IulPolicyF64, run_iul_ncf_cpu_f64,
};
pub use mechanics::{
    CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract, validate_mechanic_finiteness,
};
pub use registry::{KernelDescriptor, KernelId, KernelRegistry};
pub use rila_kernel_ir::{
    RILA_FLAG_AG54_ACTIVE, RILA_FLAG_FLOOR_ACTIVE, RILA_FLAG_HAS_CAP, RILA_FLAG_HAS_TERM_START_MVR,
    RILA_FLAG_ROP_ACTIVE, RILA_FLAG_STRATEGY_MASK, RILA_MVR_ABSENT_SENTINEL, RILA_WORKGROUP_SIZE,
    RilaGpuPolicy, RilaPackInputs, RilaParams, RilaPolicyF64, pack_rila_policy,
    run_rila_ncf_cpu_f64,
};
pub use ul_greeks::{
    DEFAULT_UL_BUMP_STEP, DEFAULT_UL_PROXIMITY_EPS, DiscontinuityPolicy, UlBlockGreeks,
    UlGreeksConfig, UlGreeksRateSource, UlGreeksUniformParams, UlKrdDualNcfResult, UlSensitivity,
    eval_bumped_ul_reserve_cpu, run_ul_greeks_cpu_multi_cell, run_ul_krd_dual_ncf_cpu,
};
pub use va_greeks::{
    DeltaSeedMode, FeeSensitivityTarget, GPU_VA_GREEKS_ABS_FLOOR, GPU_VA_GREEKS_CTE70_REL_TOL,
    GPU_VA_GREEKS_CTE95_REL_TOL, GPU_VA_GREEKS_DELTA_ABS_FLOOR, GPU_VA_GREEKS_PER_SCENARIO_REL_TOL,
    LANE_DELTA, LANE_FEE, LANE_MORTALITY, LANE_RHO, RateRhoMode, VA_LANE_ASSET_CLASS_DELTA,
    VA_LANE_DELTA, VA_LANE_FEE, VA_LANE_LAPSE, VA_LANE_MORTALITY, VA_LANE_NONE, VA_LANE_RHO,
    VA_LANE_VEGA, VA_RF_CLAMP_MAX, VA_RF_CLAMP_MIN, VaDualMonthOutcome, VaDualPathState,
    VaDualPolicySeeds, VaGbmVolMetadata, VaGreeksConfig, VaGreeksPolicyGroup, VaGreeksPolicyMeta,
    VaGreeksPolicyMetaF64, VaGreeksResult, VaGreeksRunConfig, VaGreeksSwitchPointStats,
    VaGreeksUniformParams, VaSensitivity, VaSensitivityTriple, VegaVolTarget,
    compute_va_vega_return_tangents, monthly_mortality_multiplier_derivative,
    pack_va_policy_greeks_meta, run_va_nested_greeks_cpu_f64, serde_va_sensitivity_map,
    step_va_month_dual, summarize_switch_point_greeks,
};
pub use va_nested::{
    VaGpuPolicy, VaLivingBenefitKind, VaMonthOutcome, VaNestedConfig, VaNestedResult, VaPackInputs,
    VaPathState, VaPathStateF64, VaPolicyF64, VaSwitchPointStats, VaUniformParams,
    VaValuationMetric, pack_va_policy, run_va_nested_cpu_f64, step_va_month_f64,
    summarize_switch_point_pvs, va_scenario_content_hash,
};

pub use crate::gpvad::{AccumulationMode, ReserveModelTier};
use crate::gpvad::{
    AggregateCashFlows, AggregateReserveProvenance, AllocationBasis, CashFlowTiming,
    DiscountPathSource, RegulatoryBasis, StartingAssets,
};

// Types shared between CPU and GPU (`GpuPolicyInput`, `UlPolicyInputF64`, `GpuParams`,
// `AuxTableSet`, `AuxTableRefs`) are generated from `schema::ul_kernel_schema()` into
// `generated_schema` and re-exported above.

/// Upload VA inner risk-neutral return vectors and cumulative discount factors
/// onto the shared GPU context once for reuse across multiple block dispatches.
/// Returns `None` when built without `--features gpu` or when no GPU adapter is present.
pub fn upload_va_scenario_buffer(
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    max_inner_months: u32,
) -> Option<std::sync::Arc<GpuVaScenarioBuffer>> {
    upload_va_scenario_buffer_with_digest(
        rn_returns,
        rn_disc,
        num_scenarios,
        max_inner_months,
        None,
    )
}

/// Upload VA inner risk-neutral return vectors and cumulative discount factors
/// onto the shared GPU context once, reusing an optional pre-computed
/// [`va_scenario_content_hash`] digest so callers holding immutable scenario
/// tables do not hash them twice.
pub fn upload_va_scenario_buffer_with_digest(
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    max_inner_months: u32,
    precomputed_digest: Option<u64>,
) -> Option<std::sync::Arc<GpuVaScenarioBuffer>> {
    #[cfg(feature = "gpu")]
    {
        upload_va_scenario_buffer_gpu_with_digest(
            rn_returns,
            rn_disc,
            num_scenarios,
            max_inner_months,
            precomputed_digest,
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (
            rn_returns,
            rn_disc,
            num_scenarios,
            max_inner_months,
            precomputed_digest,
        );
        None
    }
}

/// Run forward-mode AD VA Greeks across multiple policy groups, using
/// `KernelId::VariableAnnuityGreeks` on GPU when built with `--features gpu`
/// and falling back to CPU `Dual<f64, N>` when `allow_cpu_fallback == true`.
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_greeks_grouped(
    groups: &[VaGreeksPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    rn_rf: Option<&[f64]>,
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaGreeksRunConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaGreeksResult>, String> {
    run_va_nested_greeks_grouped_with_digest(
        groups,
        cached_gpu_buf,
        None,
        rw_returns,
        rn_returns,
        rn_disc,
        rn_rf,
        num_scenarios,
        mortality_table,
        lapse_table,
        config,
        allow_cpu_fallback,
    )
}

/// Variant of [`run_va_nested_greeks_grouped`] accepting a precomputed scenario
/// digest for O(1) [`GpuVaScenarioBuffer`] validation.
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_greeks_grouped_with_digest(
    groups: &[VaGreeksPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    cached_content_hash: Option<u64>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    rn_rf: Option<&[f64]>,
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaGreeksRunConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaGreeksResult>, String> {
    #[cfg(feature = "gpu")]
    {
        run_va_nested_greeks_gpu_grouped_with_digest(
            groups,
            cached_gpu_buf,
            cached_content_hash,
            rw_returns,
            rn_returns,
            rn_disc,
            rn_rf,
            num_scenarios,
            mortality_table,
            lapse_table,
            config,
            allow_cpu_fallback,
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (cached_gpu_buf, cached_content_hash);
        if !allow_cpu_fallback {
            return Err("VA Greeks GPU requested, but built without `--features gpu`".into());
        }
        groups
            .iter()
            .map(|g| {
                run_va_nested_greeks_cpu_f64(
                    g.policies,
                    g.openings,
                    g.policy_meta,
                    rw_returns,
                    rn_returns,
                    rn_disc,
                    rn_rf,
                    num_scenarios,
                    mortality_table,
                    lapse_table,
                    config,
                )
            })
            .collect()
    }
}

/// Run monthly nested-stochastic VA valuation across multiple policy groups
/// (e.g. all active VA blocks at ALM month `m`) in a single fused GPU dispatch,
/// reusing an optional pre-uploaded [`GpuVaScenarioBuffer`]. Falls back to the
/// Rayon `f64` CPU engine per group when `allow_cpu_fallback` is `true` (or
/// when built without `--features gpu`).
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_grouped(
    groups: &[VaPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaNestedResult>, String> {
    run_va_nested_grouped_with_digest(
        groups,
        cached_gpu_buf,
        None,
        rw_returns,
        rn_returns,
        rn_disc,
        num_scenarios,
        mortality_table,
        lapse_table,
        config,
        allow_cpu_fallback,
    )
}

/// Run monthly nested-stochastic VA valuation across multiple policy groups,
/// validating `cached_gpu_buf` in O(1) when `cached_content_hash` is provided
/// (computed once via [`va_scenario_content_hash`] when the immutable scenario
/// batch was created).
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_grouped_with_digest(
    groups: &[VaPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    cached_content_hash: Option<u64>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaNestedResult>, String> {
    #[cfg(feature = "gpu")]
    {
        run_va_nested_gpu_grouped_with_digest(
            groups,
            cached_gpu_buf,
            cached_content_hash,
            rw_returns,
            rn_returns,
            rn_disc,
            num_scenarios,
            mortality_table,
            lapse_table,
            config,
            allow_cpu_fallback,
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (cached_gpu_buf, cached_content_hash);
        if !allow_cpu_fallback {
            return Err(
                "VA nested GPU requested, but binary was built without --features gpu".to_string(),
            );
        }
        Ok(groups
            .iter()
            .map(|g| {
                run_va_nested_cpu_f64(
                    g.policies,
                    g.openings,
                    rw_returns,
                    rn_returns,
                    rn_disc,
                    num_scenarios,
                    mortality_table,
                    lapse_table,
                    config,
                )
            })
            .collect())
    }
}

/// Run monthly nested-stochastic VA valuation, preferring the GPU when compiled
/// with `--features gpu` and falling back to the Rayon `f64` CPU engine when
/// `allow_cpu_fallback` is `true` (or when built without `gpu`).
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested(
    policies: &[VaPolicyF64],
    openings: &[VaPathStateF64],
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
    allow_cpu_fallback: bool,
) -> Result<VaNestedResult, String> {
    #[cfg(feature = "gpu")]
    {
        run_va_nested_gpu(
            policies,
            openings,
            rw_returns,
            rn_returns,
            rn_disc,
            num_scenarios,
            mortality_table,
            lapse_table,
            config,
            allow_cpu_fallback,
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        if !allow_cpu_fallback {
            return Err(
                "VA nested GPU requested, but binary was built without --features gpu".to_string(),
            );
        }
        Ok(run_va_nested_cpu_f64(
            policies,
            openings,
            rw_returns,
            rn_returns,
            rn_disc,
            num_scenarios,
            mortality_table,
            lapse_table,
            config,
        ))
    }
}

/// Validate an optional flat `[upper_naar, mult, ...]` banded COI table.
pub(crate) fn validate_banded_coi_table(table: &[f32]) -> Result<(), String> {
    if !table.is_empty() {
        if !table.len().is_multiple_of(2) {
            return Err(format!(
                "banded_coi_table length ({}) must be even ([upper_naar, mult] pairs)",
                table.len()
            ));
        }
        let num_bands = table.len() / 2;
        let mut prev_upper = 0.0_f32;
        for i in 0..num_bands {
            let upper = table[i * 2];
            let mult = table[i * 2 + 1];
            if !mult.is_finite() || mult < 0.0 {
                return Err(format!(
                    "banded_coi_table band {i} multiplier ({mult}) must be finite and >= 0.0"
                ));
            }
            if i + 1 < num_bands {
                if !upper.is_finite() || upper <= 0.0 {
                    return Err(format!(
                        "banded_coi_table band {i} upper_naar ({upper}) must be finite and > 0.0"
                    ));
                }
                if upper <= prev_upper {
                    return Err(format!(
                        "banded_coi_table band {i} upper_naar ({upper}) must be strictly greater than previous ({prev_upper})"
                    ));
                }
                prev_upper = upper;
            }
        }
    }
    Ok(())
}

/// Configuration for GPU stochastic inner loop.
#[derive(Debug, Clone)]
pub struct GpuInnerLoopConfig {
    /// Number of stochastic scenarios per policy.
    pub num_scenarios: u32,
    /// Maximum projection months (typically 600 for UL to age 121).
    pub max_months: u32,
    /// Flat annual discount rate — the fallback prescribed path for callers
    /// that build [`AggregateReservePaths::flat`]; a production run derives
    /// the VM-20 path from its scenarios and never reads this.
    pub discount_rate: f64,
    /// Death benefit corridor factor (e.g., 2.5 for young ages, 1.0 for old).
    pub corridor_factor: f64,
    /// Monthly expense charge rate as fraction of AV.
    pub expense_rate_monthly: f64,
    /// CTE level for reserve aggregation (0.70 = CTE70).
    pub cte_level: f64,
    /// Whether to allow CPU fallback when no GPU is available.
    /// When `false` (default), returns an error if no GPU is found.
    /// When `true`, silently falls back to Rayon CPU parallelism.
    pub allow_cpu_fallback: bool,
    /// Maximum policies × scenarios before requiring GPU.
    /// Below this threshold, CPU is fine. Above, GPU is required unless
    /// `allow_cpu_fallback` is true. Default: 100,000 (e.g., 500 policies × 200 scenarios).
    pub cpu_threshold: u64,
    /// Regulatory basis of the scenario reserve (v1: VM-20).
    pub basis: RegulatoryBasis,
    /// Intra-year roll-forward convention (design D-2).
    pub timing: CashFlowTiming,
    /// The assets held against the block at the valuation date, with the
    /// basis that produced the amount — enters the reserve directly (VM-20
    /// §5.B.3, REQ-301). `StartingAssets::explicit` for a statement value;
    /// `deterministic_reserve_seed` / `StartingAssets::npr` for the others.
    pub starting_assets: StartingAssets,
    /// Aggregate cash surrender value (VM-21/22 floor; ignored under VM-20).
    pub cash_surrender_value: f64,
    /// Allocated PIMR (inside each scenario reserve under VM-21/22).
    pub allocated_pimr: f64,
    /// Accumulator workgroup tiles (`0` = auto-select via
    /// [`choose_num_tiles_and_plan`]: `1` tile for `num_scenarios >= 64`, up
    /// to `32` tiles for small scenario counts to saturate the GPU).
    pub num_tiles: u32,
    /// How the block reserve and starting assets are split back to policies
    /// (REQ-303).
    pub allocation_basis: AllocationBasis,
    /// Monthly discount rate applied to death benefit in NAAR (`DB / (1 + r) - AV`,
    /// `0.0` = undiscounted; `spec/gpu-kernel-parity` A2.5).
    pub coi_discount_rate_monthly: f64,
    /// Auxiliary read-only lookup tables (surrender charges, corridor, COI, charges,
    /// banded COI, NLG schedule). Generated from `schema::ul_kernel_schema()`.
    pub aux: AuxTableSet,
}

impl GpuInnerLoopConfig {
    /// The config-time gates: the regulatory basis, the allocation basis, and
    /// any configured `aux.banded_coi_table`. Both runners call this before projecting.
    pub fn validate(&self) -> Result<(), String> {
        self.basis.ensure_v1_supported()?;
        self.allocation_basis.ensure_v1_supported()?;
        validate_banded_coi_table(&self.aux.banded_coi_table)
    }

    /// The manifest record for a run on this config (REQ-305).
    pub fn provenance(
        &self,
        discount_source: DiscountPathSource,
        num_tiles: u32,
        accumulation_mode: AccumulationMode,
    ) -> AggregateReserveProvenance {
        AggregateReserveProvenance {
            regulatory_basis: self.basis.as_str().to_string(),
            starting_asset_basis: self.starting_assets.basis.as_str().to_string(),
            starting_assets: self.starting_assets.amount,
            discount_path_source: discount_source.as_str().to_string(),
            cash_flow_timing: self.timing.as_str().to_string(),
            cte_level: self.cte_level,
            num_scenarios: self.num_scenarios,
            allocation_basis: self.allocation_basis.as_str().to_string(),
            num_tiles,
            accumulation_mode,
            post_cte_adjustment: 0.0,
            earned_rate_source: None,
            model_tier: ReserveModelTier::SimplifiedKernel,
        }
    }
}

impl Default for GpuInnerLoopConfig {
    fn default() -> Self {
        Self {
            num_scenarios: 200,
            max_months: 600,
            discount_rate: 0.045,
            corridor_factor: 1.0,
            expense_rate_monthly: 0.001,
            cte_level: 0.70,
            allow_cpu_fallback: false,
            cpu_threshold: 100_000,
            basis: RegulatoryBasis::Vm20,
            timing: CashFlowTiming::BeginningOfMonth,
            starting_assets: StartingAssets::default(),
            cash_surrender_value: 0.0,
            allocated_pimr: 0.0,
            num_tiles: DEFAULT_NUM_TILES,
            allocation_basis: AllocationBasis::AccountValue,
            coi_discount_rate_monthly: 0.0,
            aux: AuxTableSet::default(),
        }
    }
}

/// Result of a stochastic reserve run on the aggregate contract (REQ-210).
///
/// There is deliberately no "total reserve as the sum of per-policy CTEs":
/// the block reserve is `stochastic_reserve`, and `allocated_policy_reserves`
/// is its AV pro-rata split, which sums back to it.
#[derive(Debug, Clone)]
pub struct GpuReserveResult {
    /// The block's aggregate net cash flow, `[months × scenarios]`,
    /// inflow-positive, month-major.
    pub aggregate_ncf: AggregateCashFlows,
    /// `Resv[s]` per scenario, in scenario order.
    pub scenario_reserves: Vec<f64>,
    /// The CTE over scenarios — the block reserve.
    pub stochastic_reserve: f64,
    /// Indices of the scenarios in the CTE tail, ascending by reserve.
    pub biting_scenarios: Vec<usize>,
    /// `stochastic_reserve` allocated to policies (input order) on the
    /// config's allocation basis; sums back to it.
    pub allocated_policy_reserves: Vec<f64>,
    /// Starting assets allocated to policies the same way (REQ-303).
    pub allocated_starting_assets: Vec<f64>,
    /// What the manifest records about this run (REQ-305).
    pub provenance: AggregateReserveProvenance,
    /// Number of policies processed.
    pub num_policies: usize,
    /// Number of scenarios.
    pub num_scenarios: u32,
    /// Execution time of the liability projection.
    pub gpu_elapsed: std::time::Duration,
    /// Whether the device was used (false = CPU reference).
    pub used_gpu: bool,
    /// Policy chunks dispatched (1 on the CPU path per 256 policies).
    pub chunks: usize,
    /// Accumulator tiles used on the device (1 on the CPU path).
    pub num_tiles: u32,
    /// Model tier that produced this reserve (`spec/gpu-kernel-parity` A5).
    pub model_tier: ReserveModelTier,
}

/// Configuration for GPU A/L inner-loop reserves.
///
/// Extends [`GpuInnerLoopConfig`] with asset model context so that
/// credited rate paths reflect portfolio-scenario interaction.
#[derive(Debug, Clone)]
pub struct GpuAlInnerLoopConfig {
    /// Base GPU config (scenarios, months, discount rate, CTE level, etc.).
    pub base: GpuInnerLoopConfig,
    /// A/L rate path configuration (portfolio + credited rate strategy).
    pub rate_path_config: AlRatePathConfig,
    /// CIR scenario configuration for generating fresh inner-loop scenarios.
    pub scenario_config: crate::scenario::ScenarioConfig,
    /// Current CIR factor values from the outer loop (seeds inner-loop scenarios).
    pub initial_factors: [f64; 3],
    /// Whether to capture per-scenario asset diagnostics.
    pub capture_diagnostics: bool,
}

/// Result from GPU A/L inner-loop reserve computation: the aggregate
/// reserve plus the scenario-generation and rate-path timings.
#[derive(Debug, Clone)]
pub struct GpuAlReserveResult {
    /// The liability-side result on the aggregate contract.
    pub reserve: GpuReserveResult,
    /// Starting assets the scenario reserves were seeded with (the
    /// roll-forward portfolio's statement value).
    pub starting_assets: f64,
    /// Time for CIR scenario generation.
    pub scenario_gen_elapsed: std::time::Duration,
    /// Time for CPU-side A/L rate path generation.
    pub rate_path_elapsed: std::time::Duration,
    /// Per-scenario asset diagnostics (if `capture_diagnostics` was true).
    pub asset_diagnostics: Option<Vec<ScenarioAssetDiagnostics>>,
}

/// GPU device info returned by [`gpu_probe`].
#[derive(Debug, Clone)]
pub struct GpuDeviceInfo {
    pub backend: String,
    pub device: String,
}

/// Process-wide wgpu backend selection used for adapter discovery (`#805`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuBackendSelection {
    /// Enabled backend names in canonical `wgpu::Backend::to_str()` form, `wgpu::Backend::ALL` order.
    pub enabled_backends: Vec<String>,
    /// Raw `WGPU_BACKEND` environment value when set (preserved verbatim, even if invalid/empty).
    pub wgpu_backend_override: Option<String>,
}

/// Probe for a GPU adapter and return device info from the process-wide
/// [`gpu_context_info`], ensuring `--gpu-probe` agrees with [`run_gpu_inner_loop`]
/// (including `request_device` and pipeline initialization).
/// Returns `None` if no usable GPU context initialized or the gpu feature is disabled.
#[cfg(feature = "gpu")]
pub fn gpu_probe() -> Option<GpuDeviceInfo> {
    let (backend, device) = gpu_context_info()?;
    Some(GpuDeviceInfo { backend, device })
}

/// Probe for a GPU adapter and return device info.
/// Returns `None` when the gpu feature is disabled.
#[cfg(not(feature = "gpu"))]
pub fn gpu_probe() -> Option<GpuDeviceInfo> {
    None
}

/// Return the process-wide wgpu backend selection, or `None` when compiled without `--features gpu`.
#[cfg(not(feature = "gpu"))]
pub fn gpu_backend_selection() -> Option<GpuBackendSelection> {
    None
}

// ============================================================================
// Per-pair inner-loop projection (spec/numerical-hardening PR-3)
// ============================================================================

/// Shared parameters for a single (policy, scenario) inner-loop projection.
#[derive(Debug, Clone, Copy)]
pub struct PairProjectionParams<'a> {
    /// Monthly qx by attained age month (1440 entries, ages 0–120).
    pub mortality_table: &'a [f32],
    /// Borrowed auxiliary lookup tables (`lapse_table`, surrender charges, corridor,
    /// COI, charge schedules, banded COI, NLG schedule).
    pub aux: AuxTableRefs<'a>,
    /// Fallback scalar death benefit corridor factor when `aux.corridor_table` is empty.
    pub corridor_factor: f64,
    /// Monthly discount rate applied to death benefit in NAAR (`DB / (1 + r) - AV`).
    pub coi_discount_rate_monthly: f64,
    /// Monthly expense charge as a fraction of AV (fallback when `aux.expense_rate_av_table` is empty).
    pub expense_rate_monthly: f64,
}

impl Default for PairProjectionParams<'_> {
    fn default() -> Self {
        Self {
            mortality_table: &[],
            aux: AuxTableRefs::default(),
            corridor_factor: 1.0,
            coi_discount_rate_monthly: 0.0,
            expense_rate_monthly: 0.0,
        }
    }
}

/// Result of one (policy, scenario) projection: the reserve plus the gross PV
/// legs. The gross legs are diagnostic-grade (in the `f32` mirror they carry
/// the accumulation smear the fused reserve avoids) and provide the
/// positive-definite magnitude the equivalence tolerance scales against.
#[derive(Debug, Clone, Copy)]
pub struct PairReserve<T> {
    /// `max(Σ (benefits − premiums)·v, 0)` — the fused net-cash-flow reserve.
    pub reserve: T,
    /// Gross `Σ benefits·v` (diagnostic).
    pub pv_benefits: T,
    /// Gross `Σ premiums·v` (diagnostic).
    pub pv_premiums: T,
}

/// Precompute the per-month discount curve in `f64`: `df[m] = (1+r)^(-m/12)`.
///
/// The shader consumes an `f32` truncation of this (one rounding per factor);
/// the previous per-iteration `df /= (1 + r_monthly)` running `f32` product
/// accumulated ~1e-4 relative drift by month 840 (REQ-302).
pub fn precompute_discount_factors(annual_discount_rate: f64, max_months: u32) -> Vec<f64> {
    (0..max_months)
        .map(|m| crate::common::det_math::pow(1.0 + annual_discount_rate, -(m as f64) / 12.0))
        .collect()
}

/// Reference implementation (REQ-304): project one (policy, scenario) pair
/// with **f64** accumulators, state, and discount factors. Inputs remain
/// `f32` storage (their quantization is inherent). This is the arithmetic the
/// GPU shader is validated against (REQ-305); the CPU fallback uses it
/// directly.
///
/// Reference `f64` reserve projection for one `(policy, scenario)` pair.
///
/// Delegates to the single IR-generated `f64` cash-flow kernel
/// ([`generated_kernel::project_pair_ncf_f64`]) and discounts the monthly net
/// cash flow stream (`-ncf[m] * df[m]`), guaranteeing zero drift between
/// deterministic pair reserves and aggregate stochastic reserves (A1, REQ-301).
pub fn project_pair_reserve_f64(
    policy: &impl PolicyInputRef,
    scenario_rates: &[f32],
    discount_factors: &[f64],
    params: &PairProjectionParams<'_>,
) -> PairReserve<f64> {
    let policy_f64 = policy.to_ul_f64();
    let horizon = scenario_rates.len().min(discount_factors.len());
    let ncf =
        generated_kernel::project_pair_ncf_f64(&policy_f64, &scenario_rates[..horizon], params);
    let mut net_pv: f64 = 0.0;
    let mut pv_benefits: f64 = 0.0;
    let mut pv_premiums: f64 = 0.0;
    for (m, &cf) in ncf.ncf.iter().enumerate() {
        let df = discount_factors[m];
        net_pv += (-cf) * df;
        if cf < 0.0 {
            pv_benefits += (-cf) * df;
        } else {
            pv_premiums += cf * df;
        }
    }
    PairReserve {
        reserve: net_pv.max(0.0),
        pv_benefits,
        pv_premiums,
    }
}

/// Host-side mirror of the **post-fix `f32` shader arithmetic** (fused net-CF
/// accumulator + precomputed `f32` discount factors + 1439 clamp).
///
/// Delegates to the single IR-generated `f32` shader mirror
/// ([`generated_kernel::project_pair_ncf_f32_shader_mirror`]) so the REQ-305
/// equivalence tolerance is CI-checkable without GPU hardware against the exact
/// same generated month body as `inner_loop.wgsl`.
pub fn project_pair_reserve_f32_shader_mirror(
    policy: &GpuPolicyInput,
    scenario_rates: &[f32],
    discount_factors_f32: &[f32],
    params: &PairProjectionParams<'_>,
) -> PairReserve<f32> {
    let horizon = scenario_rates.len().min(discount_factors_f32.len());
    let ncf = generated_kernel::project_pair_ncf_f32_shader_mirror(
        policy,
        &scenario_rates[..horizon],
        params,
    );
    let mut net_pv: f32 = 0.0;
    let mut pv_benefits: f32 = 0.0;
    let mut pv_premiums: f32 = 0.0;
    for (m, &cf) in ncf.ncf.iter().enumerate() {
        let df = discount_factors_f32[m];
        net_pv += (-cf) * df;
        if cf < 0.0 {
            pv_benefits += (-cf) * df;
        } else {
            pv_premiums += cf * df;
        }
    }
    PairReserve {
        reserve: net_pv.max(0.0),
        pv_benefits,
        pv_premiums,
    }
}

// ============================================================================
// Tests — REQ-305 equivalence harness (runs without GPU hardware)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Per-pair hybrid tolerance (accepted decision): absolute floor $0.05,
    /// relative arm 2e-5 × PVFB. Scaled by the GROSS benefit PV — the
    /// positive-definite flow magnitude — because f32 trajectory noise scales
    /// with gross flows, not the net reserve (a near-zero reserve on a $1M
    /// face carries the same absolute noise as a large one).
    fn pair_tolerance(pv_benefits_ref: f64) -> f64 {
        (2e-5 * pv_benefits_ref).max(0.05)
    }

    /// CTE hybrid tolerance: absolute floor $0.01, relative arm 1e-5 × PVFB.
    fn cte_tolerance(pv_benefits_ref: f64) -> f64 {
        (1e-5 * pv_benefits_ref).max(0.01)
    }

    /// Makeham-style monthly qx table, same shape as the ALM builder's default.
    fn mortality_table() -> Vec<f32> {
        (0..1440u32)
            .map(|age_month| {
                let age_years = age_month as f64 / 12.0;
                let annual_qx = 0.0005 * 1.1_f64.powf(age_years / 10.0);
                (1.0 - (1.0 - annual_qx).powf(1.0 / 12.0)) as f32
            })
            .collect()
    }

    /// Flat 5% annual lapse, converted monthly, by duration (720 months).
    fn lapse_table() -> Vec<f32> {
        let monthly = 1.0 - (1.0 - 0.05_f64).powf(1.0 / 12.0);
        vec![monthly as f32; 720]
    }

    /// Deterministic per-scenario credited-rate path: monthly rates oscillating
    /// around 4%/yr with scenario-indexed phase (no RNG — reproducible).
    fn rate_path(scenario: usize, months: u32) -> Vec<f32> {
        (0..months)
            .map(|m| {
                let base = 0.04 / 12.0;
                let wiggle = 0.02 / 12.0 * ((m as f64 * 0.13 + scenario as f64 * 0.71).sin());
                (base + wiggle) as f32
            })
            .collect()
    }

    fn policy(face: f32, months: u32, age_years: u32) -> GpuPolicyInput {
        GpuPolicyInput {
            account_value: face * 0.10,
            face_amount: face,
            premium_monthly: face * 0.008 / 12.0,
            attained_age_months: age_years * 12,
            remaining_months: months,
            policy_month: 1,
            weight: 1.0,
            ..Default::default()
        }
    }

    /// Pre-fix shader arithmetic (two gross f32 PV accumulators differenced +
    /// f32 running discount product), reproduced to document the defect the
    /// rework removes. Test-only.
    // Index loop kept deliberately — this replicates the WGSL loop 1:1.
    #[expect(clippy::needless_range_loop)]
    fn old_shader_arithmetic(
        p: &GpuPolicyInput,
        rates: &[f32],
        annual_discount: f64,
        params: &PairProjectionParams<'_>,
    ) -> f32 {
        let discount_monthly = ((1.0 + annual_discount).powf(1.0 / 12.0) - 1.0) as f32;
        let mut av = p.account_value;
        let mut inforce: f32 = 1.0;
        let mut pv_benefits: f32 = 0.0;
        let mut pv_premiums: f32 = 0.0;
        let mut df: f32 = 1.0;
        let lapse_len = params.aux.lapse_table.len();
        let max_m = (p.remaining_months as usize).min(rates.len());
        for m in 0..max_m {
            if inforce < 0.0001 {
                break;
            }
            let age_idx = ((p.attained_age_months as usize) + m).min(1439);
            let qx = params.mortality_table[age_idx];
            let cr = rates[m];
            let lapse_rate = if lapse_len > 0 {
                let dur_idx = ((p.policy_month as usize) + m).min(lapse_len - 1);
                params.aux.lapse_table[dur_idx]
            } else {
                0.0
            };
            let premium = p.premium_monthly * inforce;
            pv_premiums += premium * df;
            let db = (av * params.corridor_factor as f32).max(p.face_amount);
            let nar = (db - av).max(0.0);
            let coi = qx * nar * inforce;
            let expense = av * params.expense_rate_monthly as f32 * inforce;
            av = av + premium / inforce - coi / inforce - expense / inforce;
            av *= 1.0 + cr;
            let death_claims = qx * db * inforce;
            pv_benefits += death_claims * df;
            inforce *= 1.0 - qx;
            let lapse_payout = lapse_rate * av * inforce;
            pv_benefits += lapse_payout * df;
            inforce *= 1.0 - lapse_rate;
            df /= 1.0 + discount_monthly;
            if av <= 0.0 {
                break;
            }
        }
        (pv_benefits - pv_premiums).max(0.0)
    }

    fn standard_params<'a>(mort: &'a [f32], lapse: &'a [f32]) -> PairProjectionParams<'a> {
        PairProjectionParams {
            mortality_table: mort,
            aux: AuxTableRefs {
                lapse_table: lapse,
                ..Default::default()
            },
            corridor_factor: 1.0,
            expense_rate_monthly: 0.001,
            ..Default::default()
        }
    }

    /// REQ-305: the post-fix f32 shader arithmetic agrees with the f64
    /// reference within the hybrid tolerance, per pair and at the CTE level,
    /// across faces $10K–$1M and horizons 360–840 months.
    #[test]
    fn f32_mirror_within_hybrid_tolerance_of_f64_reference() {
        let mort = mortality_table();
        let lapse = lapse_table();
        let params = standard_params(&mort, &lapse);
        let discount = 0.045;
        for &face in &[10_000.0_f32, 100_000.0, 1_000_000.0] {
            for &months in &[360u32, 600, 840] {
                let df64 = precompute_discount_factors(discount, months);
                let df32: Vec<f32> = df64.iter().map(|&d| d as f32).collect();
                let pol = policy(face, months, 45);
                let mut refs = Vec::new();
                let mut mirrors = Vec::new();
                let mut max_pvfb: f64 = 0.0;
                for s in 0..200usize {
                    let rates = rate_path(s, months);
                    let r = project_pair_reserve_f64(&pol, &rates, &df64, &params);
                    let m32 = project_pair_reserve_f32_shader_mirror(&pol, &rates, &df32, &params);
                    let tol = pair_tolerance(r.pv_benefits);
                    let err = (r.reserve - m32.reserve as f64).abs();
                    assert!(
                        err <= tol,
                        "per-pair |err| {err:.6} > tol {tol:.6} \
                         (face {face}, months {months}, scenario {s})"
                    );
                    max_pvfb = max_pvfb.max(r.pv_benefits);
                    refs.push(r.reserve);
                    mirrors.push(m32.reserve as f64);
                }
                let cte_ref = crate::gpvad::aggregate_cte(&refs, 0.70).cte;
                let cte_mir = crate::gpvad::aggregate_cte(&mirrors, 0.70).cte;
                let cte_err = (cte_ref - cte_mir).abs();
                let tol = cte_tolerance(max_pvfb);
                assert!(
                    cte_err <= tol,
                    "CTE |err| {cte_err:.6} > tol {tol:.6} (face {face}, months {months})"
                );
            }
        }
    }

    /// Defect documentation: the pre-fix arithmetic (gross-PV difference +
    /// running f32 discount product) is strictly worse than the fused form —
    /// and materially so on a near-offsetting (well-priced) fixture, where the
    /// PVFB−PVFP cancellation amplifies f32 smear against a small reserve.
    #[test]
    fn old_arithmetic_defect_demonstration() {
        let mort = mortality_table();
        let lapse = lapse_table();
        let params = standard_params(&mort, &lapse);
        let discount = 0.045;
        let months = 840u32;
        let df64 = precompute_discount_factors(discount, months);
        let df32: Vec<f32> = df64.iter().map(|&d| d as f32).collect();

        let mut worst_old: f64 = 0.0;
        let mut worst_new: f64 = 0.0;
        for s in 0..200usize {
            let rates = rate_path(s, months);
            let pol = policy(1_000_000.0, months, 45);
            let r = project_pair_reserve_f64(&pol, &rates, &df64, &params);
            let new_err = (r.reserve
                - project_pair_reserve_f32_shader_mirror(&pol, &rates, &df32, &params).reserve
                    as f64)
                .abs();
            let old_err =
                (r.reserve - old_shader_arithmetic(&pol, &rates, discount, &params) as f64).abs();
            worst_old = worst_old.max(old_err);
            worst_new = worst_new.max(new_err);
        }
        assert!(
            worst_old > 2.0 * worst_new,
            "expected the old arithmetic to be materially worse: old {worst_old:.6} vs new {worst_new:.6}"
        );
    }

    /// The precomputed discount curve is exact at every month (no drift):
    /// spot-check the closed form against the old running f32 product.
    #[test]
    fn discount_factor_table_has_no_drift() {
        let months = 840u32;
        let annual = 0.045_f64;
        let df64 = precompute_discount_factors(annual, months);
        // closed form at month 839
        let expected = (1.0 + annual).powf(-839.0 / 12.0);
        assert!((df64[839] - expected).abs() < 1e-15);
        // old f32 running product drifts measurably from the f64 value
        let monthly = ((1.0 + annual).powf(1.0 / 12.0) - 1.0) as f32;
        let mut df_run: f32 = 1.0;
        for _ in 0..839 {
            df_run /= 1.0 + monthly;
        }
        let drift = (df_run as f64 - expected).abs() / expected;
        assert!(
            drift > 1e-6,
            "running-product drift should be measurable, got {drift:.2e}"
        );
    }

    /// Maturity: a projection that runs its full `remaining_months` endows
    /// the survivors' account value on its last month. With every decrement,
    /// charge and premium zeroed the reserve is exactly the grown AV
    /// discounted from the final month — in the f64 reference and the f32
    /// shader mirror alike. Truncating the horizon below `remaining_months`
    /// (the 360-month-cap convention) pays nothing.
    #[test]
    fn full_horizon_projection_endows_the_account_value() {
        let months = 24u32;
        let zero_q = vec![0.0f32; 1440];
        let params = PairProjectionParams {
            mortality_table: &zero_q,
            ..Default::default()
        };
        let cr = 0.003f32; // flat monthly credited rate
        let rates = vec![cr; months as usize];
        let df64 = precompute_discount_factors(0.04, months);
        let df32: Vec<f32> = df64.iter().map(|d| *d as f32).collect();
        let mut p = policy(100_000.0, months, 40);
        p.account_value = 10_000.0;
        p.premium_monthly = 0.0;

        let expected = 10_000.0 * (1.0 + cr as f64).powi(months as i32) * df64[months as usize - 1];
        let r64 = project_pair_reserve_f64(&p, &rates, &df64, &params);
        assert!(
            (r64.reserve - expected).abs() < 1e-6 * expected,
            "f64: reserve {} must be the discounted endowment {expected}",
            r64.reserve
        );
        assert!((r64.pv_benefits - expected).abs() < 1e-6 * expected);

        let r32 = project_pair_reserve_f32_shader_mirror(&p, &rates, &df32, &params);
        assert!(
            ((r32.reserve as f64) - expected).abs() < 1e-4 * expected,
            "f32 mirror: reserve {} must be the discounted endowment {expected}",
            r32.reserve
        );

        // Horizon shorter than remaining_months ⇒ truncated, no endowment.
        let short_df = &df64[..12];
        let truncated = project_pair_reserve_f64(&p, &rates[..12], short_df, &params);
        assert_eq!(truncated.reserve, 0.0);
        assert_eq!(truncated.pv_benefits, 0.0);
    }

    #[test]
    fn banded_coi_empty_is_bit_identical_and_validate_rejects_bad_tables() {
        let mort = mortality_table();
        let lapse = lapse_table();
        let base_params = standard_params(&mort, &lapse);
        let pol = policy(250_000.0, 120, 45);
        let rates = rate_path(0, 120);
        let df64 = precompute_discount_factors(0.045, 120);

        let r_base = project_pair_reserve_f64(&pol, &rates, &df64, &base_params);
        let explicit_empty = PairProjectionParams {
            aux: AuxTableRefs {
                banded_coi_table: &[],
                ..base_params.aux
            },
            ..base_params
        };
        let r_empty = project_pair_reserve_f64(&pol, &rates, &df64, &explicit_empty);
        assert_eq!(r_base.reserve.to_bits(), r_empty.reserve.to_bits());

        // Single open-ended band [0.0, 0.85] must work without underflow.
        let single_band = [0.0_f32, 0.85];
        let single_params = PairProjectionParams {
            aux: AuxTableRefs {
                banded_coi_table: &single_band,
                ..base_params.aux
            },
            ..base_params
        };
        let r_single = project_pair_reserve_f64(&pol, &rates, &df64, &single_params);
        assert!(
            r_single.reserve > r_base.reserve,
            "0.85x COI retains higher AV for lapse/maturity benefits: {} vs {}",
            r_single.reserve,
            r_base.reserve
        );

        // Config validation checks.
        let mut cfg = GpuInnerLoopConfig {
            aux: AuxTableSet {
                banded_coi_table: single_band.to_vec(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());

        cfg.aux.banded_coi_table = vec![100_000.0, 1.0, 0.9];
        assert!(cfg.validate().is_err(), "odd length must fail validate");

        cfg.aux.banded_coi_table = vec![0.0, -0.5];
        assert!(cfg.validate().is_err(), "negative mult must fail validate");

        cfg.aux.banded_coi_table = vec![0.0, 1.0, 0.0, 0.9];
        assert!(
            cfg.validate().is_err(),
            "zero upper_naar must fail validate"
        );

        cfg.aux.banded_coi_table = vec![200_000.0, 1.0, 100_000.0, 0.9, 0.0, 0.8];
        assert!(
            cfg.validate().is_err(),
            "non-increasing upper_naar must fail validate"
        );
    }

    #[test]
    fn banded_coi_selects_half_open_bands_and_f32_mirror_matches_f64() {
        let zero_q_val = 0.002_f32;
        let mort = vec![zero_q_val; 1440];
        let bands = [100_000.0_f32, 1.0, 500_000.0, 0.95, 0.0, 0.90];
        let unbanded = PairProjectionParams {
            mortality_table: &mort,
            ..Default::default()
        };
        let banded = PairProjectionParams {
            aux: AuxTableRefs {
                banded_coi_table: &bands,
                ..unbanded.aux
            },
            ..unbanded
        };
        let zero_rates = vec![0.0_f32; 1];

        // 1-month maturity endows EOP AV = av0 - coi, exposing month-0 COI directly in ncf[0].
        // Exact half-open boundary at NAAR = $100,000 -> selects band 1 (0.95).
        let at_100k = UlPolicyInputF64 {
            account_value: 10_000.0,
            face_amount: 110_000.0,
            premium_monthly: 0.0,
            attained_age_months: 40 * 12,
            remaining_months: 1,
            ..Default::default()
        };
        // Just below $100,000 -> selects band 0 (1.00).
        let below_100k = UlPolicyInputF64 {
            face_amount: 109_999.0,
            ..at_100k
        };
        let ncf_at_100k_banded =
            generated_kernel::project_pair_ncf_f64(&at_100k, &zero_rates, &banded);
        let ncf_at_100k_base =
            generated_kernel::project_pair_ncf_f64(&at_100k, &zero_rates, &unbanded);
        let ncf_below_100k_banded =
            generated_kernel::project_pair_ncf_f64(&below_100k, &zero_rates, &banded);
        let ncf_below_100k_base =
            generated_kernel::project_pair_ncf_f64(&below_100k, &zero_rates, &unbanded);

        // Below 100k multiplier is 1.00 -> matches unbanded bit-for-bit.
        assert_eq!(
            ncf_below_100k_banded.ncf[0].to_bits(),
            ncf_below_100k_base.ncf[0].to_bits()
        );
        // At exact 100k multiplier is 0.95 -> lower COI -> higher EOP AV -> larger endowment payout.
        assert!(
            ncf_at_100k_banded.ncf[0] < ncf_at_100k_base.ncf[0] - 5.0,
            "at exact $100K NAAR, 0.95x COI must leave larger EOP endowment than 1.00x: {} vs {}",
            ncf_at_100k_banded.ncf[0],
            ncf_at_100k_base.ncf[0]
        );

        // Across all 3 bands and 600 months, f32 shader mirror matches f64 reference within tolerance.
        let mort = mortality_table();
        let lapse = lapse_table();
        let base_std = standard_params(&mort, &lapse);
        let full_params = PairProjectionParams {
            aux: AuxTableRefs {
                banded_coi_table: &bands,
                ..base_std.aux
            },
            ..base_std
        };
        let months = 600u32;
        let df64 = precompute_discount_factors(0.045, months);
        let df32: Vec<f32> = df64.iter().map(|&d| d as f32).collect();
        for &face in &[75_000.0_f32, 250_000.0, 750_000.0] {
            let pol = policy(face, months, 45);
            for s in 0..20usize {
                let rates = rate_path(s, months);
                let r = project_pair_reserve_f64(&pol, &rates, &df64, &full_params);
                let m32 = project_pair_reserve_f32_shader_mirror(&pol, &rates, &df32, &full_params);
                let tol = pair_tolerance(r.pv_benefits);
                let err = (r.reserve - m32.reserve as f64).abs();
                assert!(
                    err <= tol,
                    "banded COI |err| {err:.6} > tol {tol:.6} (face {face}, scenario {s})"
                );
            }
        }
    }

    #[cfg(not(feature = "gpu"))]
    #[test]
    fn gpu_backend_selection_returns_none_without_gpu_feature() {
        assert!(gpu_backend_selection().is_none());
    }
}
