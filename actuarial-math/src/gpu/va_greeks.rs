//! Forward-mode pathwise AD Greeks (`Delta`, `Rho`, `Fee`, optional `Mortality`)
//! for the fused monthly nested-stochastic Variable Annuity engine
//! (`spec/pathwise-ad-greeks` REQ-202..REQ-204).

use std::collections::BTreeMap;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ad::{
    AdChunk, AdChunkAccumulator, AdChunkPlan, Dual, FullEngineGreeksPolicy, GPU_DUAL_LANES,
    verify_chunk_primal_invariance,
};
use crate::annuity::GmibSettlement;
use crate::policy_month::deferred_annuity::life_annuity_factor_and_derivatives;
use crate::scenario::AssetClass;
use crate::scenario::config::{Measure, ScenarioConfig};
use crate::scenario::equity_classes::AssetClassReturnModel;

use super::generated_va_greeks_kernel::{
    gbm_rho_drift_tangent_f64, lane_delta_weight_f64, lane_fee_me_d_f64, lane_fee_rider_d_f64,
    lane_gbm_mask_f64, lane_gmib_pv_d_f64, lane_mort_seed_d_f64, monthly_decrement_mult_deriv_f64,
};
use super::generated_va_kernel::{lookup_va_table_f64, va_state_is_live_f64, va_table_index_u32};
use super::va_nested::{
    VaNestedConfig, VaPackInputs, VaPathStateF64, VaPolicyF64, VaValuationMetric, step_va_month_f64,
};

pub const LANE_DELTA: usize = 0;
pub const LANE_RHO: usize = 1;
pub const LANE_FEE: usize = 2;
pub const LANE_MORTALITY: usize = 3;

/// WGSL uniform lane kind codes for chunked 3-lane VA Greeks dispatch
/// (`spec/ad-chunking-and-ul-greeks` REQ-101).
pub const VA_LANE_NONE: u32 = 0;
pub const VA_LANE_DELTA: u32 = 1;
pub const VA_LANE_ASSET_CLASS_DELTA: u32 = 2;
pub const VA_LANE_RHO: u32 = 3;
pub const VA_LANE_FEE: u32 = 4;
pub const VA_LANE_MORTALITY: u32 = 5;
pub const VA_LANE_LAPSE: u32 = 6;
pub const VA_LANE_VEGA: u32 = 7;

/// Clamped bounds on annual risk-free rate matching `extract_va_scenario_matrices`.
pub const VA_RF_CLAMP_MIN: f64 = -0.5;
pub const VA_RF_CLAMP_MAX: f64 = 1.0;

/// Equity share of the Balanced asset class (60/40 equity/fixed-income split)
/// shared across Delta, Vega, and GBM Rho-drift seeding (#618).
pub const VA_BALANCED_EQUITY_WEIGHT: f64 = 0.6;
/// Fixed-income share of the Balanced asset class (`1.0 - VA_BALANCED_EQUITY_WEIGHT`).
pub const VA_BALANCED_FI_WEIGHT: f64 = 1.0 - VA_BALANCED_EQUITY_WEIGHT;

/// Subaccount classes seeded when differentiating Delta (`spec/pathwise-ad-greeks` REQ-203).
/// Intentionally carries no `Default` impl: callers must choose explicitly when enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaSeedMode {
    /// Proportional bump across all 7 separate-account classes.
    #[serde(alias = "TotalAccountValue")]
    TotalAccountValue,
    /// Proportional bump on equity-bearing classes (`Equity`, `InternationalEquity`,
    /// `RealEstate`, `Alternatives` = 1.0; `Balanced` = 0.6; `FixedIncome`/`MoneyMarket` = 0.0),
    /// matching `#450` CDHS equity-futures hedging.
    #[serde(alias = "EquityOnly")]
    EquityOnly,
}

impl DeltaSeedMode {
    #[inline]
    pub const fn class_mask(self) -> u32 {
        match self {
            Self::TotalAccountValue => 0x7F,
            Self::EquityOnly => (1 << 0) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 6),
        }
    }

    #[inline]
    pub const fn balanced_weight(self) -> f64 {
        match self {
            Self::TotalAccountValue => 1.0,
            Self::EquityOnly => VA_BALANCED_EQUITY_WEIGHT,
        }
    }

    #[inline]
    pub const fn class_weight(self, class_idx: usize) -> f64 {
        match self {
            Self::TotalAccountValue if class_idx < 7 => 1.0,
            Self::EquityOnly => match class_idx {
                0 | 3 | 4 | 6 => 1.0,
                2 => VA_BALANCED_EQUITY_WEIGHT,
                _ => 0.0,
            },
            _ => 0.0,
        }
    }
}

/// Rate-shock definition for pathwise Rho (`spec/pathwise-ad-greeks` REQ-203).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RateRhoMode {
    /// Differentiate discount factors and market-valued GMIB annuity factors only,
    /// holding subaccount returns fixed (matches `scenario/dirsa.rs` & `BumpAndRevalue`).
    #[default]
    #[serde(alias = "DiscountOnly")]
    DiscountOnly,
    /// Additionally differentiate risk-neutral GBM equity drift and rate-derived
    /// subaccount returns. Refused loudly on externally supplied / non-GBM scenarios.
    #[serde(alias = "RiskNeutralGbmDrift")]
    RiskNeutralGbmDrift,
}

/// Contract/rider fees bumped by the Fee sensitivity lane (`spec/pathwise-ad-greeks` REQ-203).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FeeSensitivityTarget {
    /// M&E + admin (`+1/12` monthly) and all elected rider fees (`+1` annual).
    #[default]
    #[serde(alias = "AllFees")]
    AllFees,
    /// Contract M&E + admin charges only (`+1/12` monthly).
    #[serde(alias = "ContractMeAdmin")]
    ContractMeAdmin,
    /// Elected GMDB and living-benefit rider fee rates only (`+1` annual).
    #[serde(alias = "RiderFees")]
    RiderFees,
}

/// Explicit volatility target for pathwise risk-neutral GBM Vega
/// (`spec/ad-chunking-and-ul-greeks` REQ-112).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VegaVolTarget {
    /// Single-equity risk-neutral GBM (`asset_classes.is_none()`, `equity.sigma > 0`),
    /// bumping equity-linked classes `[0, 3, 4, 6]` by `1.0 * dR_eq/dsigma` and
    /// `Balanced` (`2`) by `0.6 * dR_eq/dsigma`.
    SingleEquityGbm,
    /// Multi-asset-class risk-neutral GBM volatility for a specific asset class
    /// (`AssetClassReturnModel::Gbm { sigma > 0 }` only).
    AssetClassGbm(AssetClass),
}

/// Risk-neutral GBM volatility metadata extracted from [`ScenarioConfig`] for
/// exact host-side `f64` Vega return-tangent computation (`REQ-111`, `REQ-112`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VaGbmVolMetadata {
    /// Annual volatility `sigma` when generated under `Measure::RiskNeutral`
    /// single-equity GBM (`asset_classes.is_none()`).
    pub single_equity_sigma: Option<f64>,
    /// Per-asset-class annual volatility `sigma_c` when generated under
    /// `Measure::RiskNeutral` multi-class `AssetClassReturnModel::Gbm`.
    /// Non-GBM models (`RegimeSwitching`, `StochasticVolJumps`, `RateDerived`)
    /// remain `None` and are refused loudly.
    pub asset_class_sigmas: [Option<f64>; AssetClass::COUNT],
}

impl VaGbmVolMetadata {
    /// Extract validated risk-neutral GBM volatility metadata from `cfg`.
    /// Returns all-`None` for `Measure::RealWorld` or non-GBM configurations.
    pub fn from_scenario_config(cfg: &ScenarioConfig) -> Self {
        if cfg.measure != Measure::RiskNeutral {
            return Self::default();
        }
        let mut out = Self::default();
        if cfg.asset_classes.is_none()
            && let Some(ref eq) = cfg.equity
            && eq.sigma.is_finite()
            && eq.sigma > 0.0
        {
            out.single_equity_sigma = Some(eq.sigma);
        }
        if let Some(ref mac) = cfg.asset_classes {
            for spec in &mac.classes {
                if let AssetClassReturnModel::Gbm { sigma, .. } = spec.model
                    && sigma.is_finite()
                    && sigma > 0.0
                {
                    out.asset_class_sigmas[spec.class.index()] = Some(sigma);
                }
            }
        }
        out
    }

    /// Resolve positive finite volatility `sigma` for `target`, failing loudly
    /// on `RealWorld`, non-GBM classes, or missing metadata.
    pub fn resolve_sigma(&self, target: VegaVolTarget) -> Result<f64, String> {
        let (sigma_opt, label) = match target {
            VegaVolTarget::SingleEquityGbm => (
                self.single_equity_sigma,
                "VegaVolTarget::SingleEquityGbm (requires RiskNeutral single-equity GBM with sigma > 0)".to_string(),
            ),
            VegaVolTarget::AssetClassGbm(ac) => (
                self.asset_class_sigmas[ac.index()],
                format!(
                    "VegaVolTarget::AssetClassGbm({ac:?}) (requires RiskNeutral multi-class AssetClassReturnModel::Gbm with sigma > 0)"
                ),
            ),
        };
        match sigma_opt {
            Some(s) if s.is_finite() && s > 0.0 => Ok(s),
            Some(s) => Err(format!(
                "VaSensitivity::Vega refused: non-positive or non-finite volatility {s} for {label}"
            )),
            None => Err(format!(
                "VaSensitivity::Vega refused: missing risk-neutral GBM volatility for {label}"
            )),
        }
    }
}

/// Compute exact host-side `f64` simple-return Vega tangents `dR_t / d(sigma)`
/// holding CRN normal draws `Z_t` fixed (`spec/ad-chunking-and-ul-greeks` REQ-110, REQ-111):
///
/// `dR_t / d(sigma) = (1 + R_t) * (ln(1 + R_t) - (r_f + 0.5 * sigma^2) * dt) / sigma`
/// with `dt = 1/12`.
pub fn compute_va_vega_return_tangents(
    rn_returns: &[[f64; 8]],
    rn_rf: &[f64],
    num_scenarios: usize,
    max_inner_months: usize,
    target: VegaVolTarget,
    vol_meta: &VaGbmVolMetadata,
) -> Result<Vec<[f64; 8]>, String> {
    let sigma = vol_meta.resolve_sigma(target)?;
    let total = num_scenarios * max_inner_months;
    if rn_returns.len() < total {
        return Err(format!(
            "VaVega: rn_returns length {} < {total}",
            rn_returns.len()
        ));
    }
    if rn_rf.len() < total {
        return Err(format!("VaVega: rn_rf length {} < {total}", rn_rf.len()));
    }
    let dt = 1.0_f64 / 12.0;
    let half_sig2 = 0.5 * sigma * sigma;
    let inv_sigma = 1.0 / sigma;
    let src_class = match target {
        VegaVolTarget::SingleEquityGbm => AssetClass::Equity.index(),
        VegaVolTarget::AssetClassGbm(ac) => ac.index(),
    };
    let mut out = vec![[0.0_f64; 8]; total];
    for idx in 0..total {
        let r_src = rn_returns[idx][src_class];
        let r_rf = rn_rf[idx];
        let one_plus_r = 1.0 + r_src;
        if !r_src.is_finite() || !one_plus_r.is_finite() || one_plus_r <= 0.0 {
            return Err(format!(
                "VaVega: invalid return {r_src} (1 + R_t <= 0 or non-finite) at step {idx}"
            ));
        }
        if !r_rf.is_finite() {
            return Err(format!(
                "VaVega: non-finite risk-free rate {r_rf} at step {idx}"
            ));
        }
        let d_r = one_plus_r
            * (crate::common::det_math::ln(one_plus_r) - (r_rf + half_sig2) * dt)
            * inv_sigma;
        if !d_r.is_finite() {
            return Err(format!(
                "VaVega: non-finite return tangent {d_r} at step {idx}"
            ));
        }
        match target {
            VegaVolTarget::SingleEquityGbm => {
                out[idx][AssetClass::Equity.index()] = d_r;
                out[idx][AssetClass::InternationalEquity.index()] = d_r;
                out[idx][AssetClass::RealEstate.index()] = d_r;
                out[idx][AssetClass::Alternatives.index()] = d_r;
                out[idx][AssetClass::Balanced.index()] = VA_BALANCED_EQUITY_WEIGHT * d_r;
            }
            VegaVolTarget::AssetClassGbm(ac) => {
                out[idx][ac.index()] = d_r;
            }
        }
    }
    Ok(out)
}

/// Selectable first-order Variable Annuity sensitivity lane for chunked
/// 3-lane (`vec4<f32>` / `Dual<f64, 3>`) forward-mode AD dispatch
/// (`spec/ad-chunking-and-ul-greeks` REQ-101, REQ-110).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaSensitivity {
    /// Pooled account-value Delta under `DeltaSeedMode`.
    Delta(DeltaSeedMode),
    /// Per-asset-class Delta (`dV / d(AV_c)` with `basis = sum_i inforce_i * AV_{i,c}`).
    AssetClassDelta(AssetClass),
    /// Parallel interest-rate Rho (`dV / dr`).
    Rho(RateRhoMode),
    /// Fee-rate sensitivity (`dV / df`).
    Fee(FeeSensitivityTarget),
    /// Multiplicative annual mortality sensitivity (`dV / dm` at `m = 1`).
    Mortality,
    /// Multiplicative annual voluntary lapse sensitivity (`dV / dw` at `w = 1`).
    Lapse,
    /// Pathwise risk-neutral GBM volatility sensitivity (`dV / d(sigma)`).
    Vega(VegaVolTarget),
}

impl VaSensitivity {
    /// Encode this sensitivity into the WGSL uniform `(lane_kind, lane_param)` pair.
    /// Note: for `VaSensitivity::Vega`, `va_compute.rs` overwrites `lane_param`
    /// with the runtime tangent-buffer slot index (`0, 1, ...`).
    #[inline]
    pub const fn lane_encoding(self) -> (u32, u32) {
        match self {
            Self::Delta(DeltaSeedMode::TotalAccountValue) => (VA_LANE_DELTA, 0),
            Self::Delta(DeltaSeedMode::EquityOnly) => (VA_LANE_DELTA, 1),
            Self::AssetClassDelta(c) => (VA_LANE_ASSET_CLASS_DELTA, c.index() as u32),
            Self::Rho(RateRhoMode::DiscountOnly) => (VA_LANE_RHO, 0),
            Self::Rho(RateRhoMode::RiskNeutralGbmDrift) => (VA_LANE_RHO, 1),
            Self::Fee(FeeSensitivityTarget::AllFees) => (VA_LANE_FEE, 0),
            Self::Fee(FeeSensitivityTarget::ContractMeAdmin) => (VA_LANE_FEE, 1),
            Self::Fee(FeeSensitivityTarget::RiderFees) => (VA_LANE_FEE, 2),
            Self::Mortality => (VA_LANE_MORTALITY, 0),
            Self::Lapse => (VA_LANE_LAPSE, 0),
            Self::Vega(_) => (VA_LANE_VEGA, 0),
        }
    }

    /// Canonical string key for JSON map serialization and logs.
    pub fn key_str(self) -> String {
        match self {
            Self::Delta(DeltaSeedMode::TotalAccountValue) => "delta:total_account_value".into(),
            Self::Delta(DeltaSeedMode::EquityOnly) => "delta:equity_only".into(),
            Self::AssetClassDelta(c) => format!("asset_class_delta:{}", asset_class_slug(c)),
            Self::Rho(RateRhoMode::DiscountOnly) => "rho:discount_only".into(),
            Self::Rho(RateRhoMode::RiskNeutralGbmDrift) => "rho:risk_neutral_gbm_drift".into(),
            Self::Fee(FeeSensitivityTarget::AllFees) => "fee:all_fees".into(),
            Self::Fee(FeeSensitivityTarget::ContractMeAdmin) => "fee:contract_me_admin".into(),
            Self::Fee(FeeSensitivityTarget::RiderFees) => "fee:rider_fees".into(),
            Self::Mortality => "mortality".into(),
            Self::Lapse => "lapse".into(),
            Self::Vega(VegaVolTarget::SingleEquityGbm) => "vega:single_equity_gbm".into(),
            Self::Vega(VegaVolTarget::AssetClassGbm(c)) => {
                format!("vega:asset_class_gbm:{}", asset_class_slug(c))
            }
        }
    }

    /// Parse canonical string key produced by [`Self::key_str`].
    pub fn from_key_str(s: &str) -> Result<Self, String> {
        match s {
            "delta:total_account_value" => Ok(Self::Delta(DeltaSeedMode::TotalAccountValue)),
            "delta:equity_only" => Ok(Self::Delta(DeltaSeedMode::EquityOnly)),
            "rho:discount_only" => Ok(Self::Rho(RateRhoMode::DiscountOnly)),
            "rho:risk_neutral_gbm_drift" => Ok(Self::Rho(RateRhoMode::RiskNeutralGbmDrift)),
            "fee:all_fees" => Ok(Self::Fee(FeeSensitivityTarget::AllFees)),
            "fee:contract_me_admin" => Ok(Self::Fee(FeeSensitivityTarget::ContractMeAdmin)),
            "fee:rider_fees" => Ok(Self::Fee(FeeSensitivityTarget::RiderFees)),
            "mortality" => Ok(Self::Mortality),
            "lapse" => Ok(Self::Lapse),
            "vega:single_equity_gbm" => Ok(Self::Vega(VegaVolTarget::SingleEquityGbm)),
            other => {
                if let Some(slug) = other.strip_prefix("asset_class_delta:") {
                    return asset_class_from_slug(slug)
                        .map(Self::AssetClassDelta)
                        .ok_or_else(|| {
                            format!("unknown asset class slug in VaSensitivity: {other}")
                        });
                }
                if let Some(slug) = other.strip_prefix("vega:asset_class_gbm:") {
                    return asset_class_from_slug(slug)
                        .map(|c| Self::Vega(VegaVolTarget::AssetClassGbm(c)))
                        .ok_or_else(|| {
                            format!("unknown asset class slug in VaSensitivity Vega: {other}")
                        });
                }
                Err(format!("unknown VaSensitivity key: {other}"))
            }
        }
    }
}

fn asset_class_slug(c: AssetClass) -> &'static str {
    match c {
        AssetClass::Equity => "equity",
        AssetClass::FixedIncome => "fixed_income",
        AssetClass::Balanced => "balanced",
        AssetClass::InternationalEquity => "international_equity",
        AssetClass::RealEstate => "real_estate",
        AssetClass::MoneyMarket => "money_market",
        AssetClass::Alternatives => "alternatives",
    }
}

fn asset_class_from_slug(s: &str) -> Option<AssetClass> {
    match s {
        "equity" => Some(AssetClass::Equity),
        "fixed_income" => Some(AssetClass::FixedIncome),
        "balanced" => Some(AssetClass::Balanced),
        "international_equity" => Some(AssetClass::InternationalEquity),
        "real_estate" => Some(AssetClass::RealEstate),
        "money_market" => Some(AssetClass::MoneyMarket),
        "alternatives" => Some(AssetClass::Alternatives),
        _ => None,
    }
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

/// Mean / CTE70 / CTE95 summary for one selectable [`VaSensitivity`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct VaSensitivityTriple {
    pub mean: f64,
    pub cte70: f64,
    pub cte95: f64,
    /// Normalization denominator for Delta / AssetClassDelta (`sum_i inforce_i * AV_basis_i`),
    /// or `0.0` for dollar-scale sensitivities (Rho, Fee, Mortality, Lapse).
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub basis: f64,
}

impl VaSensitivityTriple {
    /// Merge a sibling subgroup's sensitivity into `self`: basis-weighted for
    /// dimensionless Deltas (`basis > 0`), additive for dollar sensitivities.
    pub fn merge_subgroup(&mut self, other: Self) {
        if self.basis > 0.0 || other.basis > 0.0 {
            let total = self.basis + other.basis;
            let combine = |a: f64, b: f64| {
                if total > 0.0 {
                    (a * self.basis + b * other.basis) / total
                } else {
                    0.0
                }
            };
            self.mean = combine(self.mean, other.mean);
            self.cte70 = combine(self.cte70, other.cte70);
            self.cte95 = combine(self.cte95, other.cte95);
            self.basis = total;
        } else {
            self.mean += other.mean;
            self.cte70 += other.cte70;
            self.cte95 += other.cte95;
        }
    }
}

/// Serde adapter serializing `BTreeMap<VaSensitivity, VaSensitivityTriple>` as
/// a deterministic JSON object keyed by [`VaSensitivity::key_str`].
pub mod serde_va_sensitivity_map {
    use super::{VaSensitivity, VaSensitivityTriple};
    use serde::de::{MapAccess, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserializer, Serializer};
    use std::collections::BTreeMap;
    use std::fmt;

    pub fn serialize<S>(
        map: &BTreeMap<VaSensitivity, VaSensitivityTriple>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut s = serializer.serialize_map(Some(map.len()))?;
        for (k, v) in map {
            s.serialize_entry(&k.key_str(), v)?;
        }
        s.end()
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<BTreeMap<VaSensitivity, VaSensitivityTriple>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = BTreeMap<VaSensitivity, VaSensitivityTriple>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of canonical VaSensitivity keys to VaSensitivityTriple")
            }
            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = BTreeMap::new();
                while let Some((k_str, v)) = access.next_entry::<String, VaSensitivityTriple>()? {
                    let k =
                        VaSensitivity::from_key_str(&k_str).map_err(serde::de::Error::custom)?;
                    if out.insert(k, v).is_some() {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate VaSensitivity key in JSON: {k_str}"
                        )));
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

/// Opt-in configuration for Variable Annuity pathwise forward-mode AD Greeks in ALM runs
/// (`spec/pathwise-ad-greeks` REQ-203, REQ-301, D-6; `spec/ad-chunking-and-ul-greeks` REQ-101).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaGreeksConfig {
    /// Master switch. When `false` (default), VA projection and manifest output are untouched.
    #[serde(default)]
    pub enabled: bool,
    /// Required Delta seeding mode when `enabled == true`; carries no silent default.
    #[serde(default)]
    pub delta_mode: Option<DeltaSeedMode>,
    /// Rate-shock definition for pathwise Rho (default: `DiscountOnly`).
    #[serde(default)]
    pub rate_rho_mode: RateRhoMode,
    /// Fee sensitivity lane target (default: `AllFees`, recorded in `RunManifest`).
    #[serde(default)]
    pub fee_target: FeeSensitivityTarget,
    /// Whether to also populate key-rate duration profiles on VA blocks.
    #[serde(default)]
    pub compute_krd: bool,
    /// Whether to also compute multiplicative mortality sensitivity (now GPU-accelerated
    /// via a second 3-lane chunk when enabled).
    #[serde(default)]
    pub compute_mortality: bool,
    /// Optional additional sensitivities chunked into `ceil(M / 3)` GPU/CPU passes
    /// (e.g., `AssetClassDelta`, `Lapse`, secondary `Fee` splits). Duplicate keys fail loudly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_sensitivities: Vec<VaSensitivity>,
    /// Policy when a VA block's reported reserve ran on `ReserveModelTier::FullEngine`
    /// (`spec/ad-chunking-and-ul-greeks` REQ-011).
    #[serde(default)]
    pub full_engine_policy: FullEngineGreeksPolicy,
}

impl VaGreeksConfig {
    /// Build the ordered sensitivity list for [`AdChunkPlan`] validation/dispatch.
    pub fn build_chunk_plan(&self) -> Result<Option<AdChunkPlan<VaSensitivity>>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let delta_mode = self.delta_mode.ok_or_else(|| {
            "va_greeks.delta_mode is required when va_greeks.enabled is true \
             (choose `total_account_value` or `equity_only`)"
                .to_string()
        })?;
        let mut keys = Vec::with_capacity(
            3 + usize::from(self.compute_mortality) + self.extra_sensitivities.len(),
        );
        keys.push(VaSensitivity::Delta(delta_mode));
        keys.push(VaSensitivity::Rho(self.rate_rho_mode));
        keys.push(VaSensitivity::Fee(self.fee_target));
        if self.compute_mortality {
            keys.push(VaSensitivity::Mortality);
        }
        keys.extend_from_slice(&self.extra_sensitivities);
        AdChunkPlan::new(&keys, |_| false).map(Some)
    }

    /// Validate this configuration. Returns `Ok(Some(delta_mode))` when enabled and valid,
    /// `Ok(None)` when disabled, or `Err` when `delta_mode` is missing or keys duplicate.
    pub fn validate(&self) -> Result<Option<DeltaSeedMode>, String> {
        let Some(_plan) = self.build_chunk_plan()? else {
            return Ok(None);
        };
        Ok(self.delta_mode)
    }
}

pub use super::generated_schema::{VaGreeksPolicyMeta, VaGreeksUniformParams};

/// Borrowed slice of VA policies, opening states, and AD policy metadata
/// belonging to one logical block in a fused multi-block GPU Greeks dispatch.
#[derive(Clone, Copy)]
pub struct VaGreeksPolicyGroup<'a> {
    pub policies: &'a [VaPolicyF64],
    pub openings: &'a [VaPathStateF64],
    pub policy_meta: &'a [VaGreeksPolicyMetaF64],
}

/// Calibrated Higham-style relative tolerance for GPU `f32` vs. CPU `f64`
/// per-scenario VA Greeks (`spec/pathwise-ad-greeks` NFR-403).
pub const GPU_VA_GREEKS_PER_SCENARIO_REL_TOL: f64 = 5e-4;
/// Calibrated relative tolerance for GPU `f32` vs. CPU `f64` Mean / CTE70 VA Greeks.
pub const GPU_VA_GREEKS_CTE70_REL_TOL: f64 = 5e-4;
/// Calibrated relative tolerance for GPU `f32` vs. CPU `f64` CTE95 tail VA Greeks.
pub const GPU_VA_GREEKS_CTE95_REL_TOL: f64 = 1e-3;
/// Absolute floor for near-zero dimensionless Delta comparisons (`GPU f32` vs. `CPU f64`).
pub const GPU_VA_GREEKS_DELTA_ABS_FLOOR: f64 = 1e-4;
/// Absolute floor for near-zero cancelling dollar-scale PV / Rho / Fee comparisons
/// (`GPU f32` vs. `CPU f64`, e.g. `claims - rider_fees` cancellation on `$100K` VA blocks).
pub const GPU_VA_GREEKS_ABS_FLOOR: f64 = 0.10;

/// Full-precision `f64` mirror of [`VaGreeksPolicyMeta`] for exact CPU AD.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VaGreeksPolicyMetaF64 {
    pub d_gmib_pv_factor_dr: f64,
    pub d_gmib_pv_factor_dmort: f64,
    pub d_gmib_rg_dmort: f64,
    pub delta_inv_norm: f64,
    pub delta_class_mask: u32,
    pub balanced_delta_weight: f64,
}

impl VaGreeksPolicyMetaF64 {
    #[inline]
    pub fn to_gpu(&self) -> VaGreeksPolicyMeta {
        VaGreeksPolicyMeta {
            d_gmib_pv_factor_dr: self.d_gmib_pv_factor_dr as f32,
            d_gmib_pv_factor_dmort: self.d_gmib_pv_factor_dmort as f32,
            d_gmib_rg_dmort: self.d_gmib_rg_dmort as f32,
            delta_inv_norm: self.delta_inv_norm as f32,
            delta_class_mask: self.delta_class_mask,
            balanced_delta_weight: self.balanced_delta_weight as f32,
            _pad0: 0,
            _pad1: 0,
        }
    }

    #[inline]
    pub fn from_opening(
        policy: &VaPolicyF64,
        opening: &VaPathStateF64,
        delta_mode: DeltaSeedMode,
        d_gmib_pv_factor_dr: f64,
    ) -> Self {
        Self::from_opening_with_gmib(policy, opening, delta_mode, d_gmib_pv_factor_dr, 0.0, 0.0)
    }

    #[inline]
    pub fn from_opening_with_gmib(
        policy: &VaPolicyF64,
        opening: &VaPathStateF64,
        delta_mode: DeltaSeedMode,
        d_gmib_pv_factor_dr: f64,
        d_gmib_pv_factor_dmort: f64,
        d_gmib_rg_dmort: f64,
    ) -> Self {
        let basis = policy_delta_basis(policy, opening, delta_mode);
        Self {
            d_gmib_pv_factor_dr,
            d_gmib_pv_factor_dmort,
            d_gmib_rg_dmort,
            delta_inv_norm: if basis > 0.0 { 1.0 / basis } else { 0.0 },
            delta_class_mask: delta_mode.class_mask(),
            balanced_delta_weight: delta_mode.balanced_weight(),
        }
    }
}

/// Compute [`VaGreeksPolicyMetaF64`] from [`VaPackInputs`], including analytical
/// GMIB annuity-factor derivatives with respect to discount rate (`d_gmib_pv_factor_dr`)
/// and multiplicative annuitization mortality (`d_gmib_pv_factor_dmort` for
/// `a_val / a_guar` and `d_gmib_rg_dmort` for `r_g = 1 / a_guar` on `LifeAnnuityStream`).
pub fn pack_va_policy_greeks_meta(
    inputs: &VaPackInputs<'_>,
    policy: &VaPolicyF64,
    opening: &VaPathStateF64,
    delta_mode: DeltaSeedMode,
) -> Result<VaGreeksPolicyMetaF64, String> {
    let mut d_gmib_pv_factor_dr = 0.0;
    let mut d_gmib_pv_factor_dmort = 0.0;
    let mut d_gmib_rg_dmort = 0.0;
    if let Some(gmib) = &inputs.spec.gmib {
        let mat_month = inputs
            .state
            .maturity_month
            .unwrap_or(gmib.default_term_years * 12);
        let payout_start_py = mat_month.saturating_sub(1) / 12 + 2;
        let payout_start_cy = inputs
            .clock
            .issue_year
            .map(|iy| iy + mat_month.saturating_sub(1) / 12 + 1);
        let (a_guar, _, da_guar_dmort) = life_annuity_factor_and_derivatives(
            inputs.annuitization_mortality,
            inputs.annuitization_underwriting,
            inputs.spec.issue_age,
            payout_start_py,
            payout_start_cy,
            gmib.guaranteed_rate,
        )
        .map_err(|e| format!("{}: {e}", inputs.spec.product_code))?;
        let r_val = gmib
            .valuation_discount_rate
            .unwrap_or(inputs.valuation_discount_rate);
        let (_, da_val_dr, da_val_dmort) = life_annuity_factor_and_derivatives(
            inputs.annuitization_mortality,
            inputs.annuitization_underwriting,
            inputs.spec.issue_age,
            payout_start_py,
            payout_start_cy,
            r_val,
        )
        .map_err(|e| format!("{}: {e}", inputs.spec.product_code))?;
        if a_guar > 0.0 {
            let rg = 1.0 / a_guar;
            if gmib.settlement == GmibSettlement::LumpSumPv
                && gmib.valuation_discount_rate.is_none()
            {
                d_gmib_pv_factor_dr = rg * da_val_dr;
            }
            d_gmib_pv_factor_dmort =
                (da_val_dmort - policy.gmib_pv_factor * da_guar_dmort) / a_guar;
            if gmib.settlement == GmibSettlement::LifeAnnuityStream {
                d_gmib_rg_dmort = -rg * rg * da_guar_dmort;
            }
        }
    }
    Ok(VaGreeksPolicyMetaF64::from_opening_with_gmib(
        policy,
        opening,
        delta_mode,
        d_gmib_pv_factor_dr,
        d_gmib_pv_factor_dmort,
        d_gmib_rg_dmort,
    ))
}

/// Differentiable per-policy seeds passed to `generated_va_greeks_kernel::step_va_month_dual`.
#[derive(Debug, Clone, Copy)]
pub struct VaDualPolicySeeds<const N: usize> {
    pub me_plus_admin_monthly: Dual<f64, N>,
    pub gmdb_fee_rate: Dual<f64, N>,
    pub lb_fee_rate: Dual<f64, N>,
    pub gmib_pv_factor: Dual<f64, N>,
    pub wb_rate_or_gmib_rg: Dual<f64, N>,
}

/// Forward-mode AD (`Dual<f64, N>`) mirror of [`VaPathStateF64`].
#[derive(Debug, Clone, Copy)]
pub struct VaDualPathState<const N: usize> {
    pub sa: [Dual<f64, N>; 8],
    pub account_value: Dual<f64, N>,
    pub gmdb_base: Dual<f64, N>,
    pub lb_base: Dual<f64, N>,
    pub gmwb_balance_or_gawa: Dual<f64, N>,
    pub free_wd_base: Dual<f64, N>,
    pub free_wd_remaining: Dual<f64, N>,
    pub gawa_rem_or_annuity_pay: Dual<f64, N>,
    pub inforce: Dual<f64, N>,
    pub policy_month: u32,
    pub attained_age_months: u32,
    pub maturity_month: u32,
    pub flags: u32,
}

impl<const N: usize> VaDualPathState<N> {
    /// Lift a primal snapshot into `Dual<f64, N>` and seed `LANE_DELTA` for a
    /// uniform relative market shock (`d(sa[c]) = w_c * sa[c]`, `d(av) = sum_c d(sa[c])`).
    #[inline]
    pub fn from_primal_seeded(
        s: &VaPathStateF64,
        p: &VaPolicyF64,
        delta_mode: DeltaSeedMode,
    ) -> Self {
        let sa_eff = effective_subaccounts(p, s);
        let mut sa = [Dual::<f64, N>::zero(); 8];
        let mut av_d_delta = 0.0;
        for c in 0..7 {
            let d_c = delta_mode.class_weight(c) * sa_eff[c];
            av_d_delta += d_c;
            let mut d = [0.0; N];
            if N > LANE_DELTA {
                d[LANE_DELTA] = d_c;
            }
            sa[c] = Dual { val: s.sa[c], d };
        }
        let mut av_d = [0.0; N];
        if N > LANE_DELTA {
            av_d[LANE_DELTA] = av_d_delta;
        }
        Self {
            sa,
            account_value: Dual {
                val: s.account_value,
                d: av_d,
            },
            gmdb_base: Dual::constant(s.gmdb_base),
            lb_base: Dual::constant(s.lb_base),
            gmwb_balance_or_gawa: Dual::constant(s.gmwb_balance_or_gawa),
            free_wd_base: Dual::constant(s.free_wd_base),
            free_wd_remaining: Dual::constant(s.free_wd_remaining),
            gawa_rem_or_annuity_pay: Dual::constant(s.gawa_rem_or_annuity_pay),
            inforce: Dual::constant(s.inforce),
            policy_month: s.policy_month,
            attained_age_months: s.attained_age_months,
            maturity_month: s.maturity_month,
            flags: s.flags,
        }
    }
}

impl VaDualPathState<3> {
    /// Lift a primal snapshot into `Dual<f64, 3>` and seed every `Delta` /
    /// `AssetClassDelta` lane present in `slots`.
    #[inline]
    pub fn from_primal_for_slots(
        s: &VaPathStateF64,
        p: &VaPolicyF64,
        slots: [Option<VaSensitivity>; GPU_DUAL_LANES],
    ) -> Self {
        let sa_eff = effective_subaccounts(p, s);
        let mut sa = [Dual::<f64, 3>::zero(); 8];
        let mut av_d = [0.0_f64; 3];
        for c in 0..7 {
            let mut d = [0.0_f64; 3];
            for (lane, opt) in slots.iter().enumerate() {
                let (kind, param) = opt
                    .map(VaSensitivity::lane_encoding)
                    .unwrap_or((VA_LANE_NONE, 0));
                let d_c = lane_delta_weight_f64(kind, param, c as u32) * sa_eff[c];
                d[lane] = d_c;
                av_d[lane] += d_c;
            }
            sa[c] = Dual { val: s.sa[c], d };
        }
        Self {
            sa,
            account_value: Dual {
                val: s.account_value,
                d: av_d,
            },
            gmdb_base: Dual::constant(s.gmdb_base),
            lb_base: Dual::constant(s.lb_base),
            gmwb_balance_or_gawa: Dual::constant(s.gmwb_balance_or_gawa),
            free_wd_base: Dual::constant(s.free_wd_base),
            free_wd_remaining: Dual::constant(s.free_wd_remaining),
            gawa_rem_or_annuity_pay: Dual::constant(s.gawa_rem_or_annuity_pay),
            inforce: Dual::constant(s.inforce),
            policy_month: s.policy_month,
            attained_age_months: s.attained_age_months,
            maturity_month: s.maturity_month,
            flags: s.flags,
        }
    }
}

/// Output of one forward-mode AD monthly VA transition (`Dual<f64, N>`).
#[derive(Debug, Clone, Copy)]
pub struct VaDualMonthOutcome<const N: usize> {
    pub guarantee_claims: Dual<f64, N>,
    pub rider_fees: Dual<f64, N>,
    pub total_fees: Dual<f64, N>,
    pub expenses: Dual<f64, N>,
}

impl<const N: usize> Default for VaDualMonthOutcome<N> {
    #[inline]
    fn default() -> Self {
        Self {
            guarantee_claims: Dual::zero(),
            rider_fees: Dual::zero(),
            total_fees: Dual::zero(),
            expenses: Dual::zero(),
        }
    }
}

/// Advance one VA policy by one policy month in forward-mode AD (`Dual<f64, N>`).
#[inline]
pub fn step_va_month_dual<const N: usize>(
    state: &mut VaDualPathState<N>,
    p: &VaPolicyF64,
    seeds: &VaDualPolicySeeds<N>,
    returns: &[Dual<f64, N>; 8],
    q_m: Dual<f64, N>,
    w_m_base: Dual<f64, N>,
) -> VaDualMonthOutcome<N> {
    super::generated_va_greeks_kernel::step_va_month_dual(state, p, seeds, returns, q_m, w_m_base)
}

/// Configuration for a pathwise AD VA Greeks run (`spec/pathwise-ad-greeks` REQ-203;
/// `spec/ad-chunking-and-ul-greeks` REQ-101).
#[derive(Debug, Clone)]
pub struct VaGreeksRunConfig {
    pub nested: VaNestedConfig,
    /// Required Delta seeding mode; `None` is rejected loudly by [`Self::validate`].
    pub delta_mode: Option<DeltaSeedMode>,
    pub rate_rho_mode: RateRhoMode,
    pub fee_target: FeeSensitivityTarget,
    /// When `true`, appends [`VaSensitivity::Mortality`] to the chunk plan (GPU-accelerated).
    pub compute_mortality: bool,
    /// Additional sensitivities chunked into `ceil(M / 3)` GPU/CPU passes.
    pub extra_sensitivities: Vec<VaSensitivity>,
    /// `true` only when `rn_returns` was generated by `ScenarioGenerator` under
    /// `Measure::RiskNeutral` GBM (never `true` for externally supplied returns).
    pub is_risk_neutral_gbm: bool,
    /// Optional risk-neutral GBM volatility metadata required whenever any
    /// [`VaSensitivity::Vega`] sensitivity is requested (`REQ-112`).
    pub gbm_vol_meta: Option<VaGbmVolMetadata>,
}

impl VaGreeksRunConfig {
    /// Build and validate the [`AdChunkPlan`] for this run (rejecting missing
    /// `delta_mode`, duplicate keys, `RiskNeutralGbmDrift` on non-GBM scenarios,
    /// or `Vega` without matching risk-neutral GBM volatility metadata).
    pub fn chunk_plan(&self) -> Result<(DeltaSeedMode, AdChunkPlan<VaSensitivity>), String> {
        let delta_mode = self.delta_mode.ok_or_else(|| {
            "VaGreeksRunConfig: `delta_mode` is required when VA Greeks are enabled \
             (choose `DeltaSeedMode::TotalAccountValue` or `DeltaSeedMode::EquityOnly`)"
                .to_string()
        })?;
        let mut keys = Vec::with_capacity(
            3 + usize::from(self.compute_mortality) + self.extra_sensitivities.len(),
        );
        keys.push(VaSensitivity::Delta(delta_mode));
        keys.push(VaSensitivity::Rho(self.rate_rho_mode));
        keys.push(VaSensitivity::Fee(self.fee_target));
        if self.compute_mortality {
            keys.push(VaSensitivity::Mortality);
        }
        keys.extend_from_slice(&self.extra_sensitivities);
        let plan = AdChunkPlan::new(&keys, |_| false)?;
        let needs_gbm_drift = keys
            .iter()
            .any(|k| matches!(k, VaSensitivity::Rho(RateRhoMode::RiskNeutralGbmDrift)));
        if needs_gbm_drift && !self.is_risk_neutral_gbm {
            return Err(
                "VaGreeksRunConfig: `RateRhoMode::RiskNeutralGbmDrift` requires risk-neutral \
                 GBM inner scenarios (`is_risk_neutral_gbm = true`); externally supplied or \
                 non-GBM `asset_class_returns` must use `RateRhoMode::DiscountOnly`"
                    .to_string(),
            );
        }
        for key in &keys {
            if let VaSensitivity::Vega(target) = *key {
                let meta = self.gbm_vol_meta.as_ref().ok_or_else(|| {
                    format!(
                        "VaGreeksRunConfig: `VaSensitivity::Vega({target:?})` requires \
                         `gbm_vol_meta` from RiskNeutral GBM scenario configuration"
                    )
                })?;
                meta.resolve_sigma(target)?;
            }
        }
        Ok((delta_mode, plan))
    }

    pub fn validate(&self) -> Result<DeltaSeedMode, String> {
        self.chunk_plan().map(|(dm, _)| dm)
    }
}

/// Summary primal & pathwise AD Greeks at one switch point across all inner scenarios.
#[derive(Debug, Clone, PartialEq)]
pub struct VaGreeksSwitchPointStats {
    pub switch_point_month: u32,
    /// Total live pooled Delta basis at this switch point (`sum_i inforce_i * AV_basis_i`).
    pub delta_basis: f64,
    pub primal_mean: f64,
    pub primal_cte70: f64,
    pub primal_cte95: f64,
    /// Dimensionless block Delta (`dV / d(delta_basis)`).
    pub delta_mean: f64,
    pub delta_cte70: f64,
    pub delta_cte95: f64,
    /// Parallel Rho (`dV / dr` per `+1.00` annual rate shift; divide by `10_000` for 1bp DV01).
    pub rho_mean: f64,
    pub rho_cte70: f64,
    pub rho_cte95: f64,
    /// Fee sensitivity (`dV / df` per `+1.00` annual fee shift).
    pub fee_mean: f64,
    pub fee_cte70: f64,
    pub fee_cte95: f64,
    /// Optional multiplicative mortality sensitivity (`dV / dm` at `m = 1`).
    pub mortality_mean: Option<f64>,
    pub mortality_cte70: Option<f64>,
    pub mortality_cte95: Option<f64>,
    pub boundary_tie_cte70: bool,
    pub boundary_tie_cte95: bool,
    pub scenario_pvs: Vec<f64>,
    pub scenario_deltas: Vec<f64>,
    pub scenario_rhos: Vec<f64>,
    pub scenario_fees: Vec<f64>,
    pub scenario_mortalities: Option<Vec<f64>>,
    /// Additional sensitivities requested beyond the primary `(Delta, Rho, Fee)` triple,
    /// keyed by explicit [`VaSensitivity`] (`spec/ad-chunking-and-ul-greeks` REQ-101).
    pub extra_sensitivities: BTreeMap<VaSensitivity, VaSensitivityTriple>,
}

impl VaGreeksSwitchPointStats {
    /// Dollar Delta (`dV / d(eps)` for a `+100%` uniform market move) for mean / CTE70 / CTE95.
    #[inline]
    pub fn dollar_delta_mean(&self) -> f64 {
        self.delta_mean * self.delta_basis
    }

    #[inline]
    pub fn dollar_delta_cte70(&self) -> f64 {
        self.delta_cte70 * self.delta_basis
    }

    #[inline]
    pub fn dollar_delta_cte95(&self) -> f64 {
        self.delta_cte95 * self.delta_basis
    }
}

/// Complete output of a pathwise AD VA Greeks run.
#[derive(Debug, Clone)]
pub struct VaGreeksResult {
    pub switch_points: Vec<VaGreeksSwitchPointStats>,
    pub delta_mode: DeltaSeedMode,
    pub rate_rho_mode: RateRhoMode,
    pub fee_target: FeeSensitivityTarget,
    pub used_gpu: bool,
    pub elapsed_ms: f64,
}

/// Exact derivative of compound monthly mortality `q_m(m) = 1 - (1 - m * q_a)^(1/12)`
/// with respect to annual mortality multiplier `m` at `m = 1` (delegates to the
/// single-source `gpu::ir` helper emitted in `generated_va_greeks_kernel.rs`).
#[inline]
pub fn monthly_mortality_multiplier_derivative(q_m: f64) -> f64 {
    monthly_decrement_mult_deriv_f64(q_m)
}

#[inline]
fn effective_subaccounts(p: &VaPolicyF64, s: &VaPathStateF64) -> [f64; 7] {
    let sum: f64 = s.sa.iter().take(7).sum();
    if sum > 0.0 {
        std::array::from_fn(|c| s.sa[c])
    } else if s.account_value > 0.0 {
        std::array::from_fn(|c| s.account_value * p.alloc[c])
    } else {
        [0.0; 7]
    }
}

#[inline]
pub(super) fn policy_delta_basis(
    p: &VaPolicyF64,
    s: &VaPathStateF64,
    delta_mode: DeltaSeedMode,
) -> f64 {
    effective_subaccounts(p, s)
        .iter()
        .enumerate()
        .map(|(c, &bal)| delta_mode.class_weight(c) * bal)
        .sum()
}

/// Compute exact `f64` live block Delta denominators AND per-asset-class AV
/// denominators (`sum_i inforce_i * AV_{i,c}`) at each switch point for one group.
#[cfg_attr(not(feature = "gpu"), allow(dead_code))]
pub(super) fn compute_group_delta_and_class_bases(
    policies: &[VaPolicyF64],
    openings: &[VaPathStateF64],
    rw_returns: &[[f64; 8]],
    mortality_table: &[f64],
    lapse_table: &[f64],
    nested: &VaNestedConfig,
    delta_mode: DeltaSeedMode,
) -> (Vec<f64>, Vec<[f64; 7]>) {
    let num_sp = nested.switch_points.len();
    let max_t = nested.max_inner_months as usize;
    let is_live = |st: &VaPathStateF64| va_state_is_live_f64(st.flags, st.inforce);

    if nested.outer_months == 0 && nested.switch_points.as_slice() == [0] {
        let mut basis = 0.0_f64;
        let mut class_b = [0.0_f64; 7];
        for (p, o) in policies.iter().zip(openings.iter()) {
            if (p.horizon_months() as usize).min(max_t) > 0 && is_live(o) {
                basis += o.inforce * policy_delta_basis(p, o, delta_mode);
                let sa_eff = effective_subaccounts(p, o);
                for c in 0..7 {
                    class_b[c] += o.inforce * sa_eff[c];
                }
            }
        }
        return (vec![basis], vec![class_b]);
    }

    let mort_stride = nested.mort_stride;
    let lapse_stride = nested.lapse_stride;
    let mut month_to_slot = vec![u32::MAX; nested.outer_months as usize + 1];
    for (slot, &sp) in nested.switch_points.iter().enumerate() {
        if (sp as usize) < month_to_slot.len() {
            month_to_slot[sp as usize] = slot as u32;
        }
    }

    let mut bases = vec![0.0_f64; num_sp];
    let mut class_bases = vec![[0.0_f64; 7]; num_sp];
    for (p, open) in policies.iter().zip(openings.iter()) {
        let horizon = (p.horizon_months() as usize).min(max_t);
        let mort_cell = p.mort_cell_idx() as u32;
        let lapse_cell = p.lapse_cell_idx() as u32;
        let mut s = *open;
        if month_to_slot[0] != u32::MAX && horizon > 0 && is_live(&s) {
            let slot = month_to_slot[0] as usize;
            bases[slot] += s.inforce * policy_delta_basis(p, &s, delta_mode);
            let sa_eff = effective_subaccounts(p, &s);
            for c in 0..7 {
                class_bases[slot][c] += s.inforce * sa_eff[c];
            }
        }
        let outer_end = (nested.outer_months as usize)
            .min(horizon)
            .min(rw_returns.len());
        for (t, rw_r) in rw_returns.iter().enumerate().take(outer_end) {
            if !is_live(&s) {
                break;
            }
            let pm = s.policy_month;
            step_va_month_f64(
                &mut s,
                p,
                rw_r,
                lookup_va_table_f64(mortality_table, 0, mort_cell, mort_stride, pm),
                lookup_va_table_f64(lapse_table, 0, lapse_cell, lapse_stride, pm),
            );
            let next_m = t + 1;
            if next_m < month_to_slot.len() && month_to_slot[next_m] != u32::MAX {
                let slot = month_to_slot[next_m] as usize;
                if (nested.switch_points[slot] as usize) < horizon && is_live(&s) {
                    bases[slot] += s.inforce * policy_delta_basis(p, &s, delta_mode);
                    let sa_eff = effective_subaccounts(p, &s);
                    for c in 0..7 {
                        class_bases[slot][c] += s.inforce * sa_eff[c];
                    }
                }
            }
        }
    }
    (bases, class_bases)
}

#[inline]
fn build_policy_seeds_for_slots(
    p: &VaPolicyF64,
    meta: &VaGreeksPolicyMetaF64,
    slots: [Option<VaSensitivity>; GPU_DUAL_LANES],
) -> VaDualPolicySeeds<3> {
    let gmdb_elected = ((p.cfg0[0] >> 16) & 1) != 0 && p.gmdb_fee_rate > 0.0;
    let lb_elected = ((p.cfg0[0] >> 12) & 0xF) != 0 && p.lb_fee_rate > 0.0;
    let mut d_me = [0.0_f64; 3];
    let mut d_gmdb = [0.0_f64; 3];
    let mut d_lb = [0.0_f64; 3];
    let mut d_gmib = [0.0_f64; 3];
    let mut d_rg = [0.0_f64; 3];
    for (lane, opt) in slots.iter().enumerate() {
        let (kind, param) = opt
            .map(VaSensitivity::lane_encoding)
            .unwrap_or((VA_LANE_NONE, 0));
        d_me[lane] = lane_fee_me_d_f64(kind, param);
        d_gmdb[lane] = lane_fee_rider_d_f64(kind, param, gmdb_elected);
        d_lb[lane] = lane_fee_rider_d_f64(kind, param, lb_elected);
        d_gmib[lane] =
            lane_gmib_pv_d_f64(kind, meta.d_gmib_pv_factor_dr, meta.d_gmib_pv_factor_dmort);
        d_rg[lane] = lane_mort_seed_d_f64(kind, meta.d_gmib_rg_dmort);
    }
    VaDualPolicySeeds {
        me_plus_admin_monthly: Dual {
            val: p.me_plus_admin_monthly,
            d: d_me,
        },
        gmdb_fee_rate: Dual {
            val: p.gmdb_fee_rate,
            d: d_gmdb,
        },
        lb_fee_rate: Dual {
            val: p.lb_fee_rate,
            d: d_lb,
        },
        gmib_pv_factor: Dual {
            val: p.gmib_pv_factor,
            d: d_gmib,
        },
        wb_rate_or_gmib_rg: Dual {
            val: p.wb_rate_or_gmib_rg,
            d: d_rg,
        },
    }
}

#[inline]
fn build_dual_returns_for_slots(
    raw: &[f64; 8],
    slots: [Option<VaSensitivity>; GPU_DUAL_LANES],
    r_rf: Option<f64>,
    vega_lane_rows: [Option<&[f64; 8]>; GPU_DUAL_LANES],
) -> ([Dual<f64, 3>; 8], f64) {
    let mut out = [Dual::<f64, 3>::zero(); 8];
    let (d_rf, rf_val) = match r_rf {
        Some(rf) if rf > VA_RF_CLAMP_MIN && rf < VA_RF_CLAMP_MAX => (1.0, rf),
        Some(rf) => (0.0, rf),
        None => (1.0, 0.0),
    };
    let gbm_mask: [f64; GPU_DUAL_LANES] = std::array::from_fn(|lane| {
        let (kind, param) = slots[lane]
            .map(VaSensitivity::lane_encoding)
            .unwrap_or((VA_LANE_NONE, 0));
        lane_gbm_mask_f64(kind, param)
    });
    let has_gbm_drift = gbm_mask.iter().any(|&w| w != 0.0);
    let has_vega = vega_lane_rows.iter().any(Option::is_some);
    if (has_gbm_drift && d_rf != 0.0) || has_vega {
        let d_rho: [f64; 8] = if has_gbm_drift && d_rf != 0.0 {
            let r_eq = raw[AssetClass::Equity.index()];
            let r_fi = raw[AssetClass::FixedIncome.index()];
            std::array::from_fn(|c| {
                if c < 7 {
                    gbm_rho_drift_tangent_f64(c as u32, raw[c], r_eq, r_fi, rf_val)
                } else {
                    0.0
                }
            })
        } else {
            [0.0; 8]
        };
        for c in 0..8 {
            let mut d = [0.0; 3];
            for lane in 0..GPU_DUAL_LANES {
                if has_gbm_drift && d_rf != 0.0 && gbm_mask[lane] != 0.0 {
                    d[lane] = d_rho[c] * gbm_mask[lane];
                } else if let Some(vrow) = vega_lane_rows[lane] {
                    d[lane] = vrow[c];
                }
            }
            out[c] = Dual { val: raw[c], d };
        }
    } else {
        for c in 0..8 {
            out[c] = Dual::constant(raw[c]);
        }
    }
    (out, d_rf)
}

/// Summarize per-scenario primal PVs and pathwise tangents into Mean, CTE70,
/// and CTE95 using the exact primal scenario ranking and boundary-tie detection.
pub fn summarize_switch_point_greeks<const N: usize>(
    switch_point_month: u32,
    delta_basis: f64,
    scenario_duals: &[Dual<f64, N>],
    has_mortality: bool,
) -> VaGreeksSwitchPointStats {
    let n = scenario_duals.len();
    let inv_basis = if delta_basis > 0.0 {
        1.0 / delta_basis
    } else {
        0.0
    };
    let mort_active = has_mortality && N > LANE_MORTALITY;

    if n == 0 {
        return VaGreeksSwitchPointStats {
            switch_point_month,
            delta_basis,
            primal_mean: 0.0,
            primal_cte70: 0.0,
            primal_cte95: 0.0,
            delta_mean: 0.0,
            delta_cte70: 0.0,
            delta_cte95: 0.0,
            rho_mean: 0.0,
            rho_cte70: 0.0,
            rho_cte95: 0.0,
            fee_mean: 0.0,
            fee_cte70: 0.0,
            fee_cte95: 0.0,
            mortality_mean: mort_active.then_some(0.0),
            mortality_cte70: mort_active.then_some(0.0),
            mortality_cte95: mort_active.then_some(0.0),
            boundary_tie_cte70: false,
            boundary_tie_cte95: false,
            scenario_pvs: Vec::new(),
            scenario_deltas: Vec::new(),
            scenario_rhos: Vec::new(),
            scenario_fees: Vec::new(),
            scenario_mortalities: mort_active.then(Vec::new),
            extra_sensitivities: BTreeMap::new(),
        };
    }

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        scenario_duals[a]
            .val
            .total_cmp(&scenario_duals[b].val)
            .then_with(|| a.cmp(&b))
    });

    let mean_dual = |indices: &[usize]| -> Dual<f64, N> {
        let mut sum = Dual::<f64, N>::zero();
        for &idx in indices {
            sum += scenario_duals[idx];
        }
        sum / (indices.len() as f64)
    };
    let cte_stats = |level: f64| -> (Dual<f64, N>, bool) {
        let tail = (((1.0 - level) * n as f64).ceil() as usize).clamp(1, n);
        let cut = n - tail;
        let tie = cut > 0 && {
            let cut_v = scenario_duals[order[cut]].val;
            let below_v = scenario_duals[order[cut - 1]].val;
            (cut_v - below_v).abs() <= 1e-12 * cut_v.abs().max(1.0)
        };
        (mean_dual(&order[cut..]), tie)
    };

    let mean = mean_dual(&order);
    let (cte70, boundary_tie_cte70) = cte_stats(0.70);
    let (cte95, boundary_tie_cte95) = cte_stats(0.95);

    VaGreeksSwitchPointStats {
        switch_point_month,
        delta_basis,
        primal_mean: mean.val,
        primal_cte70: cte70.val,
        primal_cte95: cte95.val,
        delta_mean: mean.d[LANE_DELTA] * inv_basis,
        delta_cte70: cte70.d[LANE_DELTA] * inv_basis,
        delta_cte95: cte95.d[LANE_DELTA] * inv_basis,
        rho_mean: mean.d[LANE_RHO],
        rho_cte70: cte70.d[LANE_RHO],
        rho_cte95: cte95.d[LANE_RHO],
        fee_mean: mean.d[LANE_FEE],
        fee_cte70: cte70.d[LANE_FEE],
        fee_cte95: cte95.d[LANE_FEE],
        mortality_mean: mort_active.then(|| mean.d[LANE_MORTALITY]),
        mortality_cte70: mort_active.then(|| cte70.d[LANE_MORTALITY]),
        mortality_cte95: mort_active.then(|| cte95.d[LANE_MORTALITY]),
        boundary_tie_cte70,
        boundary_tie_cte95,
        scenario_pvs: scenario_duals.iter().map(|d| d.val).collect(),
        scenario_deltas: scenario_duals
            .iter()
            .map(|d| d.d[LANE_DELTA] * inv_basis)
            .collect(),
        scenario_rhos: scenario_duals.iter().map(|d| d.d[LANE_RHO]).collect(),
        scenario_fees: scenario_duals.iter().map(|d| d.d[LANE_FEE]).collect(),
        scenario_mortalities: mort_active
            .then(|| scenario_duals.iter().map(|d| d.d[LANE_MORTALITY]).collect()),
        extra_sensitivities: BTreeMap::new(),
    }
}

/// Shared multi-chunk assembly used by BOTH CPU `Dual<f64, 3>` and GPU `vec4<f32>`
/// VA Greeks runners (`spec/ad-chunking-and-ul-greeks` REQ-001, REQ-002, REQ-101).
///
/// Validates finiteness on every `(chunk, scenario)` dual, enforces unconditional
/// production [`verify_chunk_primal_invariance`] on chunk `c >= 1`, and assembles
/// all requested sensitivities strictly by explicit key via [`AdChunkAccumulator`].
#[allow(clippy::too_many_arguments)]
pub(super) fn assemble_va_switch_point_from_chunks(
    switch_point_month: u32,
    plan: &AdChunkPlan<VaSensitivity>,
    delta_mode: DeltaSeedMode,
    rate_rho_mode: RateRhoMode,
    fee_target: FeeSensitivityTarget,
    delta_basis: f64,
    class_bases: [f64; 7],
    chunk_scenario_duals: &[Vec<Dual<f64, 3>>],
    primal_rel_tol: f64,
    primal_abs_floor: f64,
) -> Result<VaGreeksSwitchPointStats, String> {
    if chunk_scenario_duals.len() != plan.chunks().len() {
        return Err(format!(
            "VA Greeks chunk count mismatch: got {}, expected {}",
            chunk_scenario_duals.len(),
            plan.chunks().len()
        ));
    }
    let Some(base_duals) = chunk_scenario_duals.first() else {
        return Err("VA Greeks chunk plan has zero device chunks".into());
    };
    let n = base_duals.len();
    for (ci, duals) in chunk_scenario_duals.iter().enumerate() {
        if duals.len() != n {
            return Err(format!(
                "VA Greeks chunk {ci}: scenario count {} != chunk 0 count {n}",
                duals.len()
            ));
        }
        for (s, d) in duals.iter().enumerate() {
            if !d.is_finite_all() {
                return Err(format!(
                    "VaGreeks: non-finite primal or tangent at switch_point={switch_point_month}, chunk={ci}, scenario={s}: {d:?}"
                ));
            }
            if ci > 0 {
                verify_chunk_primal_invariance(
                    ci,
                    base_duals[s].val,
                    d.val,
                    primal_rel_tol,
                    primal_abs_floor,
                )?;
            }
        }
    }

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        base_duals[a]
            .val
            .total_cmp(&base_duals[b].val)
            .then_with(|| a.cmp(&b))
    });
    let mean_of = |vals: &[f64], idxs: &[usize]| -> f64 {
        if idxs.is_empty() {
            0.0
        } else {
            idxs.iter().map(|&i| vals[i]).sum::<f64>() / (idxs.len() as f64)
        }
    };
    let cte_cut = |level: f64| -> (usize, bool) {
        if n == 0 {
            return (0, false);
        }
        let tail = (((1.0 - level) * n as f64).ceil() as usize).clamp(1, n);
        let cut = n - tail;
        let tie = cut > 0 && {
            let cut_v = base_duals[order[cut]].val;
            let below_v = base_duals[order[cut - 1]].val;
            (cut_v - below_v).abs() <= 1e-12 * cut_v.abs().max(1.0)
        };
        (cut, tie)
    };

    let scenario_pvs: Vec<f64> = base_duals.iter().map(|d| d.val).collect();
    let (cut70, boundary_tie_cte70) = cte_cut(0.70);
    let (cut95, boundary_tie_cte95) = cte_cut(0.95);
    let primal_mean = mean_of(&scenario_pvs, &order);
    let primal_cte70 = mean_of(&scenario_pvs, &order[cut70..]);
    let primal_cte95 = mean_of(&scenario_pvs, &order[cut95..]);

    let sensitivity_basis = |key: VaSensitivity| -> f64 {
        match key {
            VaSensitivity::Delta(m) if m == delta_mode => delta_basis,
            VaSensitivity::Delta(DeltaSeedMode::TotalAccountValue) => class_bases.iter().sum(),
            VaSensitivity::Delta(DeltaSeedMode::EquityOnly) => class_bases
                .iter()
                .enumerate()
                .map(|(c, &b)| DeltaSeedMode::EquityOnly.class_weight(c) * b)
                .sum(),
            VaSensitivity::AssetClassDelta(c) => class_bases[c.index()],
            _ => 0.0,
        }
    };

    let mut acc = AdChunkAccumulator::<VaSensitivity, (VaSensitivityTriple, Vec<f64>)>::new(plan);
    for (chunk, duals) in plan.chunks().iter().zip(chunk_scenario_duals.iter()) {
        let chunk_pvs: Vec<f64> = duals.iter().map(|d| d.val).collect();
        let chunk_primal_mean = mean_of(&chunk_pvs, &order);
        let mut lane_vals: [Option<(VaSensitivityTriple, Vec<f64>)>; GPU_DUAL_LANES] =
            [None, None, None];
        for (lane, opt_key) in chunk.slots.iter().enumerate() {
            let Some(key) = *opt_key else {
                continue;
            };
            let basis = sensitivity_basis(key);
            let scale = if basis > 0.0 { 1.0 / basis } else { 1.0 };
            let per_scen: Vec<f64> = duals.iter().map(|d| d.d[lane] * scale).collect();
            let triple = VaSensitivityTriple {
                mean: mean_of(&per_scen, &order),
                cte70: mean_of(&per_scen, &order[cut70..]),
                cte95: mean_of(&per_scen, &order[cut95..]),
                basis,
            };
            lane_vals[lane] = Some((triple, per_scen));
        }
        acc.record_chunk(
            chunk,
            chunk_primal_mean,
            lane_vals,
            primal_rel_tol,
            primal_abs_floor,
        )?;
    }
    let (_, mut assembled) = acc.finish()?;

    let primary_delta = VaSensitivity::Delta(delta_mode);
    let primary_rho = VaSensitivity::Rho(rate_rho_mode);
    let primary_fee = VaSensitivity::Fee(fee_target);
    let (d_triple, scenario_deltas) = assembled
        .remove(&primary_delta)
        .ok_or_else(|| "missing primary Delta in VA chunk assembly".to_string())?;
    let (r_triple, scenario_rhos) = assembled
        .remove(&primary_rho)
        .ok_or_else(|| "missing primary Rho in VA chunk assembly".to_string())?;
    let (f_triple, scenario_fees) = assembled
        .remove(&primary_fee)
        .ok_or_else(|| "missing primary Fee in VA chunk assembly".to_string())?;
    let (mortality_mean, mortality_cte70, mortality_cte95, scenario_mortalities) =
        if let Some((mt, ms)) = assembled.get(&VaSensitivity::Mortality) {
            (
                Some(mt.mean),
                Some(mt.cte70),
                Some(mt.cte95),
                Some(ms.clone()),
            )
        } else {
            (None, None, None, None)
        };
    let extra_sensitivities: BTreeMap<VaSensitivity, VaSensitivityTriple> = assembled
        .into_iter()
        .map(|(k, (triple, _))| (k, triple))
        .collect();

    Ok(VaGreeksSwitchPointStats {
        switch_point_month,
        delta_basis,
        primal_mean,
        primal_cte70,
        primal_cte95,
        delta_mean: d_triple.mean,
        delta_cte70: d_triple.cte70,
        delta_cte95: d_triple.cte95,
        rho_mean: r_triple.mean,
        rho_cte70: r_triple.cte70,
        rho_cte95: r_triple.cte95,
        fee_mean: f_triple.mean,
        fee_cte70: f_triple.cte70,
        fee_cte95: f_triple.cte95,
        mortality_mean,
        mortality_cte70,
        mortality_cte95,
        boundary_tie_cte70,
        boundary_tie_cte95,
        scenario_pvs,
        scenario_deltas,
        scenario_rhos,
        scenario_fees,
        scenario_mortalities,
        extra_sensitivities,
    })
}

/// Fused Rayon-parallel `f64` forward-mode AD CPU engine for monthly
/// nested-stochastic VA Greeks (chunked in 3-lane `Dual<f64, 3>` passes matching
/// GPU `vec4<f32>` 1-to-1; `spec/ad-chunking-and-ul-greeks` REQ-101).
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_greeks_cpu_f64(
    policies: &[VaPolicyF64],
    openings: &[VaPathStateF64],
    policy_meta: &[VaGreeksPolicyMetaF64],
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    rn_rf: Option<&[f64]>,
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaGreeksRunConfig,
) -> Result<VaGreeksResult, String> {
    let t0 = std::time::Instant::now();
    let (delta_mode, plan) = config.chunk_plan()?;
    if policies.len() != openings.len() || policies.len() != policy_meta.len() {
        return Err(format!(
            "VaGreeks: mismatched policy slice lengths (policies={}, openings={}, meta={})",
            policies.len(),
            openings.len(),
            policy_meta.len()
        ));
    }
    let max_t = config.nested.max_inner_months as usize;
    let expected_rn = num_scenarios * max_t;
    let expected_disc = num_scenarios * (max_t + 1);
    if rn_returns.len() < expected_rn {
        return Err(format!(
            "VaGreeks: rn_returns length {} < {expected_rn}",
            rn_returns.len()
        ));
    }
    if rn_disc.len() < expected_disc
        || rn_disc
            .iter()
            .take(expected_disc)
            .any(|d| !d.is_finite() || *d <= 0.0)
    {
        return Err("VaGreeks: rn_disc missing, non-finite, or non-positive".into());
    }
    let needs_gbm_drift = plan.chunks().iter().any(|c| {
        c.slots.iter().any(|s| {
            matches!(
                s,
                Some(VaSensitivity::Rho(RateRhoMode::RiskNeutralGbmDrift))
            )
        })
    });
    let vega_targets: Vec<VegaVolTarget> = plan
        .chunks()
        .iter()
        .flat_map(|c| c.lane_keys().map(|(_, k)| k))
        .filter_map(|k| match k {
            VaSensitivity::Vega(t) => Some(t),
            _ => None,
        })
        .collect();
    if (needs_gbm_drift || !vega_targets.is_empty()) && rn_rf.is_none() {
        return Err(
            "VaGreeks: `RateRhoMode::RiskNeutralGbmDrift` and `VaSensitivity::Vega` require `rn_rf` slice"
                .into(),
        );
    }
    if let Some(rf) = rn_rf
        && (rf.len() < expected_rn || rf.iter().take(expected_rn).any(|v| !v.is_finite()))
    {
        return Err("VaGreeks: rn_rf short or contains non-finite value".into());
    }
    let mut vega_tangents: BTreeMap<VegaVolTarget, Vec<[f64; 8]>> = BTreeMap::new();
    if !vega_targets.is_empty() {
        let vol_meta = config
            .gbm_vol_meta
            .as_ref()
            .expect("chunk_plan validated gbm_vol_meta for Vega");
        let rf_slice = rn_rf.expect("validated rn_rf presence for Vega");
        for target in vega_targets {
            let tangents = compute_va_vega_return_tangents(
                rn_returns,
                rf_slice,
                num_scenarios,
                max_t,
                target,
                vol_meta,
            )?;
            vega_tangents.insert(target, tangents);
        }
    }

    let nested = &config.nested;
    let num_sp = nested.switch_points.len();
    let disc_stride = max_t + 1;
    let mort_stride = nested.mort_stride as usize;
    let lapse_stride = nested.lapse_stride as usize;
    let is_gpvad = nested.metric == VaValuationMetric::Ag43Gpvad;
    let acc_len = num_sp * num_scenarios * if is_gpvad { max_t } else { 1 };

    let mut month_to_slot = vec![u32::MAX; nested.outer_months as usize + 1];
    for (slot, &sp) in nested.switch_points.iter().enumerate() {
        if (sp as usize) < month_to_slot.len() {
            month_to_slot[sp as usize] = slot as u32;
        }
    }
    let any_mort = plan
        .chunks()
        .iter()
        .any(|c| c.slots.contains(&Some(VaSensitivity::Mortality)));
    let any_lapse = plan
        .chunks()
        .iter()
        .any(|c| c.slots.contains(&Some(VaSensitivity::Lapse)));
    let mort_deriv_table: Vec<f64> = if any_mort {
        mortality_table
            .iter()
            .map(|&q| monthly_mortality_multiplier_derivative(q))
            .collect()
    } else {
        Vec::new()
    };
    let lapse_deriv_table: Vec<f64> = if any_lapse {
        lapse_table
            .iter()
            .map(|&w| monthly_mortality_multiplier_derivative(w))
            .collect()
    } else {
        Vec::new()
    };

    // Walk outer backbone once and snapshot all policies + compute bases.
    let (delta_bases, class_bases) = compute_group_delta_and_class_bases(
        policies,
        openings,
        rw_returns,
        mortality_table,
        lapse_table,
        nested,
        delta_mode,
    );

    let num_chunks = plan.chunks().len();
    let mut sp_chunk_duals: Vec<Vec<Vec<Dual<f64, 3>>>> =
        vec![Vec::with_capacity(num_chunks); num_sp];

    for chunk in plan.chunks() {
        let chunk_vega: [Option<&[[f64; 8]]>; GPU_DUAL_LANES] = std::array::from_fn(|j| {
            if let Some(VaSensitivity::Vega(target)) = chunk.slots[j] {
                vega_tangents.get(&target).map(Vec::as_slice)
            } else {
                None
            }
        });
        let agg = run_va_nested_greeks_cpu_f64_chunk(
            policies,
            openings,
            policy_meta,
            rw_returns,
            rn_returns,
            rn_disc,
            rn_rf,
            chunk_vega,
            num_scenarios,
            mortality_table,
            lapse_table,
            &mort_deriv_table,
            &lapse_deriv_table,
            nested,
            &month_to_slot,
            chunk,
            acc_len,
            disc_stride,
            mort_stride,
            lapse_stride,
            is_gpvad,
        );
        for (slot, &sp) in nested.switch_points.iter().enumerate() {
            let scenario_duals: Vec<Dual<f64, 3>> = if is_gpvad {
                let sp_usize = (sp as usize).min(max_t);
                (0..num_scenarios)
                    .map(|n| {
                        let cf_base = (slot * num_scenarios + n) * max_t;
                        let mut cum = Dual::<f64, 3>::zero();
                        let mut max_def = Dual::<f64, 3>::zero();
                        for t in sp_usize..max_t {
                            cum += agg[cf_base + t];
                            if cum.val > max_def.val {
                                max_def = cum;
                            }
                        }
                        max_def
                    })
                    .collect()
            } else {
                let start = slot * num_scenarios;
                agg[start..start + num_scenarios].to_vec()
            };
            sp_chunk_duals[slot].push(scenario_duals);
        }
    }

    let mut switch_points = Vec::with_capacity(num_sp);
    for (slot, &sp) in nested.switch_points.iter().enumerate() {
        switch_points.push(assemble_va_switch_point_from_chunks(
            sp,
            &plan,
            delta_mode,
            config.rate_rho_mode,
            config.fee_target,
            delta_bases[slot],
            class_bases[slot],
            &sp_chunk_duals[slot],
            0.0,
            0.0,
        )?);
    }

    Ok(VaGreeksResult {
        switch_points,
        delta_mode,
        rate_rho_mode: config.rate_rho_mode,
        fee_target: config.fee_target,
        used_gpu: false,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_va_nested_greeks_cpu_f64_chunk(
    policies: &[VaPolicyF64],
    openings: &[VaPathStateF64],
    policy_meta: &[VaGreeksPolicyMetaF64],
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    rn_rf: Option<&[f64]>,
    chunk_vega: [Option<&[[f64; 8]]>; GPU_DUAL_LANES],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    mort_deriv_table: &[f64],
    lapse_deriv_table: &[f64],
    nested: &VaNestedConfig,
    month_to_slot: &[u32],
    chunk: &AdChunk<VaSensitivity>,
    acc_len: usize,
    disc_stride: usize,
    mort_stride: usize,
    lapse_stride: usize,
    is_gpvad: bool,
) -> Vec<Dual<f64, 3>> {
    let max_t = nested.max_inner_months as usize;
    let num_sp = nested.switch_points.len();
    let slots = chunk.slots;
    let mort_lanes: [bool; 3] = std::array::from_fn(|j| slots[j] == Some(VaSensitivity::Mortality));
    let lapse_lanes: [bool; 3] = std::array::from_fn(|j| slots[j] == Some(VaSensitivity::Lapse));
    let rho_lanes: [bool; 3] =
        std::array::from_fn(|j| matches!(slots[j], Some(VaSensitivity::Rho(_))));

    const CPU_POLICY_TILE: usize = 64;
    let tile_aggs: Vec<Vec<Dual<f64, 3>>> = policies
        .par_chunks(CPU_POLICY_TILE)
        .zip(openings.par_chunks(CPU_POLICY_TILE))
        .zip(policy_meta.par_chunks(CPU_POLICY_TILE))
        .map(|((p_tile, o_tile), m_tile)| {
            let mut acc = vec![Dual::<f64, 3>::zero(); acc_len];
            for ((p, open), meta) in p_tile.iter().zip(o_tile.iter()).zip(m_tile.iter()) {
                let horizon = (p.horizon_months() as usize).min(max_t);
                let mort_cell = p.mort_cell_idx() as u32;
                let lapse_cell = p.lapse_cell_idx() as u32;
                let mort_stride_u32 = mort_stride as u32;
                let lapse_stride_u32 = lapse_stride as u32;
                let lookup_q_primal = |pm: u32| -> f64 {
                    lookup_va_table_f64(mortality_table, 0, mort_cell, mort_stride_u32, pm)
                };
                let lookup_q_dual = |pm: u32| -> Dual<f64, 3> {
                    if mort_stride == 0 || mortality_table.is_empty() {
                        return Dual::zero();
                    }
                    let idx = va_table_index_u32(0, mort_cell, mort_stride_u32, pm) as usize;
                    let mut d = [0.0; 3];
                    for (j, &active) in mort_lanes.iter().enumerate() {
                        if active {
                            d[j] = mort_deriv_table[idx];
                        }
                    }
                    Dual {
                        val: mortality_table[idx],
                        d,
                    }
                };
                let lookup_w_primal = |pm: u32| -> f64 {
                    lookup_va_table_f64(lapse_table, 0, lapse_cell, lapse_stride_u32, pm)
                };
                let lookup_w_dual = |pm: u32| -> Dual<f64, 3> {
                    if lapse_stride == 0 || lapse_table.is_empty() {
                        return Dual::zero();
                    }
                    let idx = va_table_index_u32(0, lapse_cell, lapse_stride_u32, pm) as usize;
                    let mut d = [0.0; 3];
                    for (j, &active) in lapse_lanes.iter().enumerate() {
                        if active {
                            d[j] = lapse_deriv_table[idx];
                        }
                    }
                    Dual {
                        val: lapse_table[idx],
                        d,
                    }
                };

                let mut snaps = vec![VaPathStateF64::default(); num_sp];
                let mut snap_valid = vec![false; num_sp];
                let mut s = *open;
                let is_live = |st: &VaPathStateF64| va_state_is_live_f64(st.flags, st.inforce);
                if month_to_slot[0] != u32::MAX {
                    let slot = month_to_slot[0] as usize;
                    snaps[slot] = s;
                    snap_valid[slot] = is_live(&s);
                }
                let outer_end = (nested.outer_months as usize)
                    .min(horizon)
                    .min(rw_returns.len());
                for (t, rw_r) in rw_returns.iter().enumerate().take(outer_end) {
                    if !is_live(&s) {
                        break;
                    }
                    let pm = s.policy_month;
                    step_va_month_f64(&mut s, p, rw_r, lookup_q_primal(pm), lookup_w_primal(pm));
                    let next_m = t + 1;
                    if next_m < month_to_slot.len() && month_to_slot[next_m] != u32::MAX {
                        let slot = month_to_slot[next_m] as usize;
                        snaps[slot] = s;
                        snap_valid[slot] = is_live(&s);
                    }
                }

                let seeds = build_policy_seeds_for_slots(p, meta, slots);

                for (slot, &sp_u32) in nested.switch_points.iter().enumerate() {
                    let sp = sp_u32 as usize;
                    if !snap_valid[slot] || sp >= horizon {
                        continue;
                    }
                    let snap = &snaps[slot];
                    let seeded = VaDualPathState::from_primal_for_slots(snap, p, slots);
                    let row_off = slot * num_scenarios;

                    for n in 0..num_scenarios {
                        let mut st = seeded;
                        let rn_off = n * max_t;
                        let d_off = n * disc_stride;
                        let inv_d_sp = 1.0 / rn_disc[d_off + sp];
                        let mut active_rate_months = 0.0_f64;
                        let mut pv = Dual::<f64, 3>::zero();
                        let cf_base = (row_off + n) * max_t;

                        for t in sp..horizon {
                            if !va_state_is_live_f64(st.flags, st.inforce.val) {
                                break;
                            }
                            let q_m = lookup_q_dual(st.policy_month);
                            let w_m = lookup_w_dual(st.policy_month);
                            let vega_rows: [Option<&[f64; 8]>; GPU_DUAL_LANES] =
                                std::array::from_fn(|j| chunk_vega[j].map(|s| &s[rn_off + t]));
                            let (ret_dual, d_rf) = build_dual_returns_for_slots(
                                &rn_returns[rn_off + t],
                                slots,
                                rn_rf.map(|s| s[rn_off + t]),
                                vega_rows,
                            );
                            active_rate_months += d_rf;
                            let out = step_va_month_dual(&mut st, p, &seeds, &ret_dual, q_m, w_m);
                            let disc_val = rn_disc[d_off + t + 1] * inv_d_sp;
                            let mut disc_d = [0.0; 3];
                            let d_disc = -(active_rate_months / 12.0) * disc_val;
                            for (j, &active) in rho_lanes.iter().enumerate() {
                                if active {
                                    disc_d[j] = d_disc;
                                }
                            }
                            let disc = Dual {
                                val: disc_val,
                                d: disc_d,
                            };
                            match nested.metric {
                                VaValuationMetric::GuaranteeClaimsPv => {
                                    pv += out.guarantee_claims * disc;
                                }
                                VaValuationMetric::NetGuaranteeCostPv => {
                                    pv += (out.guarantee_claims - out.rider_fees) * disc;
                                }
                                VaValuationMetric::Ag43Gpvad => {
                                    acc[cf_base + t] += (out.guarantee_claims + out.expenses
                                        - out.total_fees)
                                        * disc;
                                }
                            }
                        }
                        if !is_gpvad {
                            acc[row_off + n] += pv;
                        }
                    }
                }
            }
            acc
        })
        .collect();
    let mut total = vec![Dual::<f64, 3>::zero(); acc_len];
    for tile in tile_aggs {
        for (x, y) in total.iter_mut().zip(&tile) {
            *x += *y;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn va_greeks_enums_serialize_snake_case_and_accept_legacy_pascal_case() {
        let cfg = VaGreeksConfig {
            enabled: true,
            delta_mode: Some(DeltaSeedMode::EquityOnly),
            rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
            fee_target: FeeSensitivityTarget::ContractMeAdmin,
            compute_krd: true,
            compute_mortality: false,
            extra_sensitivities: vec![
                VaSensitivity::AssetClassDelta(AssetClass::Equity),
                VaSensitivity::Lapse,
            ],
            full_engine_policy: FullEngineGreeksPolicy::SimplifiedKernelProxy,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"equity_only\""), "{json}");
        assert!(json.contains("\"risk_neutral_gbm_drift\""), "{json}");
        assert!(json.contains("\"contract_me_admin\""), "{json}");
        let roundtrip: VaGreeksConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, cfg);

        let legacy = r#"{
            "enabled": true,
            "delta_mode": "TotalAccountValue",
            "rate_rho_mode": "DiscountOnly",
            "fee_target": "RiderFees"
        }"#;
        let parsed: VaGreeksConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.delta_mode, Some(DeltaSeedMode::TotalAccountValue));
        assert_eq!(parsed.rate_rho_mode, RateRhoMode::DiscountOnly);
        assert_eq!(parsed.fee_target, FeeSensitivityTarget::RiderFees);
    }
}
