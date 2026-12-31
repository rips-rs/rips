//! Batch scenario generation with Rayon parallelism.

use nalgebra::DMatrix;
use rand::RngExt;
use rand_chacha::ChaCha12Rng;
use rand_distr::{Distribution, Poisson, StandardNormal};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::ScenarioError;
use super::cir::{self, CirFactor};
use super::config::{CurveConstruction, Measure, ScenarioConfig};
use super::equity::EquityProcess;
use super::equity_classes::{AssetClassReturnModel, RateDerivedKind, Regime};
use super::{STREAM_CREDIT, STREAM_IDIOSYNCRATIC, STREAM_MAIN, scenario_rng};
use crate::parallel::should_use_parallel;
use crate::scenario::AssetClass;

/// Identifies a scenario-derived assumption value stamped onto a
/// [`GeneratedMonth`] at scenario-build time (`derived-assumptions` spec).
/// The value is resolved from a `GoesBlend` over the GOES columns; the key
/// names which assumption it feeds so downstream resolution can read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivedKey {
    /// Drives an earned-rate assumption.
    EarnedRate,
    /// Drives a discount/credit-spread assumption.
    DiscountSpread,
}

/// One month of generated economic data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedMonth {
    /// Month index (0-based).
    pub month: u32,
    /// Annualized short rate (sum of factors, converted from continuous).
    pub risk_free_rate: f64,
    /// Credit spread (from config, flat).
    pub credit_spread: f64,
    /// Yield curve: (tenor_months, annual_rate) pairs.
    pub yield_curve: Vec<(u32, f64)>,
    /// Monthly equity total return (if single-equity is configured).
    /// `None` when `asset_classes` is used instead.
    pub equity_return: Option<f64>,
    /// Per-asset-class monthly returns (if `asset_classes` is configured).
    /// `None` when single-equity or no equity is configured.
    /// Order matches the declaration order of GBM classes in
    /// `MultiAssetClassConfig.classes`.
    pub asset_class_returns: Option<Vec<(AssetClass, f64)>>,
    /// Raw CIR factor values (for inner-loop re-calibration).
    pub factor_values: [f64; 3],
    /// Scenario-derived assumption values resolved at scenario-build time
    /// (`derived-assumptions` spec). Empty for every non-GOES generator and for
    /// GOES loads with no referenced blends — so default runs are byte-identical
    /// (NFR-001) and the raw GOES columns are never retained here (NFR-004).
    #[serde(default)]
    pub derived: Vec<(DerivedKey, f64)>,
}

/// A complete scenario path (one realization).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedScenario {
    /// Scenario index (0-based).
    pub scenario_index: u32,
    /// Monthly data for the projection horizon.
    pub months: Vec<GeneratedMonth>,
}

/// Index of the declared tenor whose absolute distance to `tenor_months` is
/// smallest (`None` if `tenors` is empty).
fn closest_tenor_index(tenors: &[u32], tenor_months: u32) -> Option<usize> {
    let target = tenor_months as i64;
    tenors
        .iter()
        .enumerate()
        .min_by_key(|(_, t)| (**t as i64 - target).abs())
        .map(|(idx, _)| idx)
}

/// Closest-tenor lookup on a yield curve. Returns the par yield at the
/// declared tenor whose absolute distance to `tenor_months` is smallest.
/// If the curve is empty (cannot happen post-validation), returns 0.0.
#[cfg(test)]
fn yield_at_closest_tenor(curve: &[(u32, f64)], tenor_months: u32) -> f64 {
    let target = tenor_months as i64;
    curve
        .iter()
        .min_by_key(|(t, _)| (*t as i64 - target).abs())
        .map(|(_, y)| *y)
        .unwrap_or(0.0)
}

/// One compiled per-class return model, in declaration order.
///
/// `z_index` (for correlated-diffusion classes) is the row in the correlated
/// draw vector — i.e., `3 + diffusion_position`, where `diffusion_position`
/// counts only the correlated-diffusion classes (`Gbm` / `RegimeSwitching`)
/// preceding this one.
enum CompiledClass {
    Gbm {
        class: AssetClass,
        process: EquityProcess,
        z_index: usize,
    },
    ShortRate {
        class: AssetClass,
    },
    Duration {
        class: AssetClass,
        years: f64,
        tenor_idx: Option<usize>,
    },
    /// RSLN-2 (esg-equity-regimes S4). The within-regime return uses the
    /// regime's `EquityProcess` against the correlated normal `z[z_index]`;
    /// the regime transition uses the idiosyncratic side-RNG.
    RegimeSwitching {
        class: AssetClass,
        low: EquityProcess,
        high: EquityProcess,
        p_low_to_high: f64,
        p_high_to_low: f64,
        initial_regime: Regime,
        z_index: usize,
    },
    /// Stochastic-vol-with-jumps (esg-equity-regimes S4). The diffusion uses the
    /// instantaneous vol against the correlated normal `z[z_index]`; the log-vol
    /// AR(1) shock and the compound-Poisson jumps use the idiosyncratic side-RNG.
    StochasticVolJumps {
        class: AssetClass,
        mu: f64,
        ln_sigma_bar: f64,
        vol_persistence: f64,
        vol_of_vol: f64,
        jump_poisson: Option<Poisson<f64>>,
        jump_mean: f64,
        jump_vol: f64,
        z_index: usize,
    },
}

impl CompiledClass {
    fn class(&self) -> AssetClass {
        match self {
            CompiledClass::Gbm { class, .. }
            | CompiledClass::ShortRate { class }
            | CompiledClass::Duration { class, .. }
            | CompiledClass::RegimeSwitching { class, .. }
            | CompiledClass::StochasticVolJumps { class, .. } => *class,
        }
    }

    /// Whether this class draws idiosyncratic randomness and carries per-path
    /// state (gates side-RNG construction). (esg-equity-regimes S4)
    fn is_stateful(&self) -> bool {
        matches!(
            self,
            CompiledClass::RegimeSwitching { .. } | CompiledClass::StochasticVolJumps { .. }
        )
    }

    /// Initial per-path runtime state for this class. (esg-equity-regimes S4)
    fn initial_runtime(&self) -> ClassRuntime {
        match self {
            CompiledClass::RegimeSwitching { initial_regime, .. } => {
                ClassRuntime::Regime(*initial_regime)
            }
            // Initial log-vol is the long-run level `ln σ̄`.
            CompiledClass::StochasticVolJumps { ln_sigma_bar, .. } => {
                ClassRuntime::LogVol(*ln_sigma_bar)
            }
            _ => ClassRuntime::None,
        }
    }
}

/// Per-path mutable runtime state for a class, carried month-to-month within a
/// single scenario.
enum ClassRuntime {
    /// Stateless class (Gbm / ShortRate).
    None,
    /// Previous-month par yield at the class's closest tenor (`Duration`),
    /// avoiding a full `yield_curve.clone()` every month.
    DurationPrev(f64),
    /// Current regime for an RSLN-2 class.
    Regime(Regime),
    /// Current log-volatility `ln σ` for a stochastic-vol-with-jumps class.
    LogVol(f64),
}

/// Generates batches of economic scenarios from a 3-factor CIR model.
pub struct ScenarioGenerator {
    config: ScenarioConfig,
    cholesky_l: DMatrix<f64>,
    factors: [CirFactor; 3],
    /// Precomputed CIR bond-price constants per tenor when `CurveConstruction::Independent`
    /// is active (`None` in `FactorLoadings` mode).
    precomputed_tenors: Option<Vec<cir::PrecomputedTenorCurvePoint>>,
    /// Precomputed Nelson-Siegel loadings per tenor when `CurveConstruction::FactorLoadings`
    /// is active (`None` in `Independent` mode).
    precomputed_loaded_tenors: Option<Vec<cir::PrecomputedLoadedTenor>>,
    /// Precomputed index into `config.tenors` for `mean_reversion.mrp_tenor_months`.
    mrp_tenor_idx: Option<usize>,
    equity: Option<EquityProcess>,
    /// Compiled per-class return models in declaration order. Empty when
    /// `config.asset_classes` is not set.
    classes: Vec<CompiledClass>,
}

impl ScenarioGenerator {
    /// Create a new generator, validating the config and computing the
    /// Cholesky decomposition of the correlation matrix.
    pub fn new(config: ScenarioConfig) -> Result<Self, ScenarioError> {
        let (_warnings, cholesky_l) = config.validate_and_build_cholesky()?;

        let factors = [
            CirFactor::from(&config.factors[0]),
            CirFactor::from(&config.factors[1]),
            CirFactor::from(&config.factors[2]),
        ];

        let (precomputed_tenors, precomputed_loaded_tenors) = match &config.curve_construction {
            CurveConstruction::Independent => {
                let dynamic_factor = config.mean_reversion.as_ref().map(|mr| mr.target_factor);
                (
                    Some(cir::precompute_yield_curve_table(
                        &factors,
                        &config.tenors,
                        dynamic_factor,
                    )),
                    None,
                )
            }
            CurveConstruction::FactorLoadings { lambda } => (
                None,
                Some(cir::precompute_loaded_curve_table(&config.tenors, *lambda)),
            ),
        };
        let mrp_tenor_idx = config
            .mean_reversion
            .as_ref()
            .and_then(|mr| closest_tenor_index(&config.tenors, mr.mrp_tenor_months));

        let equity = config.equity.as_ref().map(|eq| EquityProcess {
            mu: eq.mu,
            sigma: eq.sigma,
        });

        let classes = config
            .asset_classes
            .as_ref()
            .map(|ac| {
                let mut compiled = Vec::with_capacity(ac.classes.len());
                // Counts correlated-diffusion classes (Gbm / RegimeSwitching) to
                // assign each its row in the Cholesky-correlated draw vector.
                let mut diffusion_position = 0usize;
                for spec in &ac.classes {
                    let entry = match &spec.model {
                        AssetClassReturnModel::Gbm { mu, sigma } => {
                            let z_index = 3 + diffusion_position;
                            diffusion_position += 1;
                            CompiledClass::Gbm {
                                class: spec.class,
                                process: EquityProcess {
                                    mu: *mu,
                                    sigma: *sigma,
                                },
                                z_index,
                            }
                        }
                        AssetClassReturnModel::RegimeSwitching {
                            mu_low,
                            sigma_low,
                            mu_high,
                            sigma_high,
                            p_low_to_high,
                            p_high_to_low,
                            initial_regime,
                        } => {
                            let z_index = 3 + diffusion_position;
                            diffusion_position += 1;
                            CompiledClass::RegimeSwitching {
                                class: spec.class,
                                low: EquityProcess {
                                    mu: *mu_low,
                                    sigma: *sigma_low,
                                },
                                high: EquityProcess {
                                    mu: *mu_high,
                                    sigma: *sigma_high,
                                },
                                p_low_to_high: *p_low_to_high,
                                p_high_to_low: *p_high_to_low,
                                initial_regime: *initial_regime,
                                z_index,
                            }
                        }
                        AssetClassReturnModel::StochasticVolJumps {
                            mu,
                            sigma_bar,
                            vol_persistence,
                            vol_of_vol,
                            jump_intensity,
                            jump_mean,
                            jump_vol,
                        } => {
                            let z_index = 3 + diffusion_position;
                            diffusion_position += 1;
                            // σ̄ = 0 ⇒ ln σ̄ = −∞, handled as a zero-diffusion
                            // (pure drift + jumps) class in the step.
                            let ln_sigma_bar = if *sigma_bar > 0.0 {
                                crate::common::det_math::ln(*sigma_bar)
                            } else {
                                f64::NEG_INFINITY
                            };
                            let dt = 1.0 / 12.0;
                            let jump_poisson = if *jump_intensity > 0.0 {
                                Poisson::new(*jump_intensity * dt).ok()
                            } else {
                                None
                            };
                            CompiledClass::StochasticVolJumps {
                                class: spec.class,
                                mu: *mu,
                                ln_sigma_bar,
                                vol_persistence: *vol_persistence,
                                vol_of_vol: *vol_of_vol,
                                jump_poisson,
                                jump_mean: *jump_mean,
                                jump_vol: *jump_vol,
                                z_index,
                            }
                        }
                        AssetClassReturnModel::RateDerived { kind } => match kind {
                            RateDerivedKind::ShortRate => {
                                CompiledClass::ShortRate { class: spec.class }
                            }
                            RateDerivedKind::Duration { years } => {
                                let target_tenor = (*years * 12.0).round() as u32;
                                CompiledClass::Duration {
                                    class: spec.class,
                                    years: *years,
                                    tenor_idx: closest_tenor_index(&config.tenors, target_tenor),
                                }
                            }
                        },
                    };
                    compiled.push(entry);
                }
                compiled
            })
            .unwrap_or_default();

        Ok(Self {
            config,
            cholesky_l,
            factors,
            precomputed_tenors,
            precomputed_loaded_tenors,
            mrp_tenor_idx,
            equity,
            classes,
        })
    }

    /// Generate all scenarios. Uses Rayon parallelism for large batch sizes.
    pub fn generate(&self) -> Vec<GeneratedScenario> {
        let n = self.config.num_scenarios as usize;
        let indices: Vec<u32> = (0..self.config.num_scenarios).collect();

        if should_use_parallel(n) {
            indices
                .par_iter()
                .map(|&i| self.generate_single(i))
                .collect()
        } else {
            indices.iter().map(|&i| self.generate_single(i)).collect()
        }
    }

    /// Build the yield curve per the configured construction mode (esg-cir-goes
    /// S2). `Independent` is the analytic 3-factor CIR curve (bit-identical
    /// default); `FactorLoadings` uses the Nelson-Siegel loading map.
    fn build_curve(&self, factors: &[CirFactor; 3], r: &[f64; 3]) -> Vec<(u32, f64)> {
        match &self.config.curve_construction {
            CurveConstruction::Independent => match &self.precomputed_tenors {
                Some(table) => cir::build_yield_curve_precomputed(table, factors, r),
                None => cir::build_yield_curve(factors, r, &self.config.tenors),
            },
            CurveConstruction::FactorLoadings { lambda } => match &self.precomputed_loaded_tenors {
                Some(table) => cir::build_yield_curve_loaded_precomputed(table, r),
                None => cir::build_yield_curve_loaded(r, &self.config.tenors, *lambda),
            },
        }
    }

    /// Short rate per the configured construction mode (consistent with the curve).
    fn short_rate_for(&self, r: &[f64; 3]) -> f64 {
        match &self.config.curve_construction {
            CurveConstruction::Independent => cir::annualized_short_rate(r),
            CurveConstruction::FactorLoadings { .. } => cir::short_rate_loaded(r),
        }
    }

    /// Generate a single scenario path with deterministic seeding.
    pub fn generate_single(&self, scenario_index: u32) -> GeneratedScenario {
        let mut rng = scenario_rng(self.config.seed, STREAM_MAIN, scenario_index);
        let dt: f64 = 1.0 / 12.0;
        let dim = self.cholesky_l.nrows();

        let mut r = self.config.initial_factors;
        // Per-scenario mutable copy of the factors. The dynamic Mean-Reversion
        // Point (esg-cir-goes S2) retargets `theta` per month per path; without
        // MRP this copy is never mutated, so results are bit-identical (NFR-001).
        let mut factors = self.factors.clone();
        // Per-path cumulative prefix sums of the simulated MRP-tenor rate
        // (`prefix[0] = 0.0`, `prefix[k] = sum(history[..k])`) for O(1) monthly
        // blended MRP evaluation; empty/unused unless `mean_reversion` is configured.
        let mut mrp_prefix: Vec<f64> = if self.config.mean_reversion.is_some() {
            let mut v = Vec::with_capacity(self.config.projection_months as usize + 1);
            v.push(0.0);
            v
        } else {
            Vec::new()
        };

        // Seed t=0 curve once if any Duration-derived class is present, storing
        // only each Duration class's scalar previous yield in `runtime` (zero
        // per-month `yield_curve.clone()`).
        let init_curve = if self
            .classes
            .iter()
            .any(|c| matches!(c, CompiledClass::Duration { .. }))
        {
            Some(self.build_curve(&factors, &self.config.initial_factors))
        } else {
            None
        };

        // Idiosyncratic side-RNG for stateful classes (esg-equity-regimes S4):
        // regime transitions, log-vol shocks, and compound-Poisson jumps draw
        // from a separate, deterministically-seeded stream so the correlated draw
        // order is untouched. Built only when a stateful class is present — so
        // configs without the new models are byte-identical to master (NFR-001).
        let mut idio_rng: Option<ChaCha12Rng> = self
            .classes
            .iter()
            .any(|c| c.is_stateful())
            .then(|| scenario_rng(self.config.seed, STREAM_IDIOSYNCRATIC, scenario_index));
        // Per-path runtime state, parallel to `self.classes`.
        let mut runtime: Vec<ClassRuntime> = self
            .classes
            .iter()
            .map(|c| match c {
                CompiledClass::Duration { tenor_idx, .. } => {
                    let prev = init_curve
                        .as_ref()
                        .zip(*tenor_idx)
                        .map(|(curve, idx)| curve[idx].1)
                        .unwrap_or(0.0);
                    ClassRuntime::DurationPrev(prev)
                }
                _ => c.initial_runtime(),
            })
            .collect();

        // Stochastic credit (esg-stochastic-credit S5): a separate per-scenario
        // credit RNG + OAS state, built only when `credit` is configured. The
        // credit innovation is `rate_beta·z[0] + √(1−β²)·η` (η from this RNG), so
        // a negative `rate_beta` widens spreads as the rate level shock falls
        // (flight-to-quality). `None` ⇒ flat passthrough, no RNG (NFR-001).
        let mut credit_rng: Option<ChaCha12Rng> = self
            .config
            .credit
            .as_ref()
            .map(|_| scenario_rng(self.config.seed, STREAM_CREDIT, scenario_index));
        let mut credit_oas: f64 = self
            .config
            .credit
            .as_ref()
            .map(|c| c.excess_return().oas0)
            .unwrap_or(0.0);
        let sqrt_dt = dt.sqrt();
        let credit_idio_scale = self.config.credit.as_ref().map(|c| {
            let beta = c.excess_return().rate_beta;
            (1.0 - beta * beta).max(0.0).sqrt()
        });

        let mut months = Vec::with_capacity(self.config.projection_months as usize);

        // Stack buffers for <= 8 correlated factors (3 CIR + up to 5 correlated
        // equity classes), with a single hoisted heap allocation fallback for > 8.
        let mut eps_stack = [0.0f64; 8];
        let mut z_stack = [0.0f64; 8];
        let mut eps_heap = if dim > 8 {
            vec![0.0f64; dim]
        } else {
            Vec::new()
        };
        let mut z_heap = if dim > 8 {
            vec![0.0f64; dim]
        } else {
            Vec::new()
        };
        let epsilon: &mut [f64] = if dim <= 8 {
            &mut eps_stack[..dim]
        } else {
            &mut eps_heap[..dim]
        };
        let z: &mut [f64] = if dim <= 8 {
            &mut z_stack[..dim]
        } else {
            &mut z_heap[..dim]
        };

        for month in 0..self.config.projection_months {
            // Draw independent standard normals
            for e in epsilon.iter_mut() {
                *e = StandardNormal.sample(&mut rng);
            }

            // Correlate via lower-triangular Cholesky: Z = L · ε
            for (i, z_i) in z.iter_mut().enumerate() {
                let mut sum = 0.0f64;
                for (j, &eps_j) in epsilon[..=i].iter().enumerate() {
                    sum += self.cholesky_l[(i, j)] * eps_j;
                }
                *z_i = sum;
            }

            // Step CIR factors. The level factor (index 0) uses the configured
            // floor (esg-cir-goes S2; default FullTruncation ⇒ 0.0, bit-identical);
            // slope/curvature keep the non-negative floor. The floor tracks the
            // level factor's *live* theta (the MRP, when enabled).
            let level_floor = self.config.floor.level_floor(factors[0].theta);
            for i in 0..3 {
                let floor = if i == 0 { level_floor } else { 0.0 };
                r[i] = factors[i].step_floored(r[i], dt, z[i], floor);
            }

            // Compute short rate and yield curve per the construction mode.
            let risk_free_rate = self.short_rate_for(&r);
            let yield_curve = self.build_curve(&factors, &r);

            // Dynamic Mean-Reversion Point (esg-cir-goes S2): blend the trailing
            // MRP-tenor rate and retarget the level factor's theta for the next
            // step. No-op when `mean_reversion` is None (NFR-001).
            if let Some(mr) = &self.config.mean_reversion {
                let mrp_rate = self
                    .mrp_tenor_idx
                    .map(|idx| yield_curve[idx].1)
                    .unwrap_or(0.0);
                let next_sum = mrp_prefix.last().copied().unwrap_or(0.0) + mrp_rate;
                mrp_prefix.push(next_sum);
                factors[mr.target_factor].theta = mr.blended_mrp_from_prefix(&mrp_prefix);
            }

            // Step single-equity if configured (takes z[3])
            let equity_return = self.equity.as_ref().map(|eq| {
                // Under the risk-neutral measure equity drifts at the risk-free
                // rate (esg-risk-neutral S6); RealWorld keeps the configured mu
                // (bit-identical). z[3] is the equity correlated normal.
                match self.config.measure {
                    Measure::RealWorld => eq.monthly_return(dt, z[3]),
                    Measure::RiskNeutral => eq.monthly_return_with_drift(dt, z[3], risk_free_rate),
                }
            });

            // Per-class returns (Gbm via z, RateDerived via the rate path)
            let asset_class_returns = if self.classes.is_empty() {
                None
            } else {
                let mut out = Vec::with_capacity(self.classes.len());
                for (idx, compiled) in self.classes.iter().enumerate() {
                    let ret = match compiled {
                        CompiledClass::Gbm {
                            process, z_index, ..
                        } => match self.config.measure {
                            Measure::RealWorld => process.monthly_return(dt, z[*z_index]),
                            Measure::RiskNeutral => {
                                process.monthly_return_with_drift(dt, z[*z_index], risk_free_rate)
                            }
                        },
                        CompiledClass::ShortRate { .. } => {
                            crate::common::det_math::pow(1.0 + risk_free_rate, dt) - 1.0
                        }
                        CompiledClass::Duration {
                            years, tenor_idx, ..
                        } => {
                            let prev = match runtime[idx] {
                                ClassRuntime::DurationPrev(v) => v,
                                _ => 0.0,
                            };
                            let curr = tenor_idx.map(|ti| yield_curve[ti].1).unwrap_or(0.0);
                            runtime[idx] = ClassRuntime::DurationPrev(curr);
                            let delta = curr - prev;
                            // r ≈ y_prev · dt − duration · Δy
                            prev * dt - years * delta
                        }
                        CompiledClass::RegimeSwitching {
                            low,
                            high,
                            p_low_to_high,
                            p_high_to_low,
                            z_index,
                            ..
                        } => {
                            // Current regime → within-regime log-normal return
                            // against the rate-correlated normal z[z_index].
                            let regime = match runtime[idx] {
                                ClassRuntime::Regime(rg) => rg,
                                _ => Regime::Low,
                            };
                            let process = match regime {
                                Regime::Low => low,
                                Regime::High => high,
                            };
                            let ret = process.monthly_return(dt, z[*z_index]);
                            // Transition for next month via the idiosyncratic RNG.
                            if let Some(rng) = idio_rng.as_mut() {
                                let u: f64 = rng.random();
                                let next = match regime {
                                    Regime::Low if u < *p_low_to_high => Regime::High,
                                    Regime::High if u < *p_high_to_low => Regime::Low,
                                    keep => keep,
                                };
                                runtime[idx] = ClassRuntime::Regime(next);
                            }
                            ret
                        }
                        CompiledClass::StochasticVolJumps {
                            mu,
                            ln_sigma_bar,
                            vol_persistence,
                            vol_of_vol,
                            jump_poisson,
                            jump_mean,
                            jump_vol,
                            z_index,
                            ..
                        } => {
                            let ln_sigma_prev = match runtime[idx] {
                                ClassRuntime::LogVol(v) => v,
                                _ => *ln_sigma_bar,
                            };
                            // Fallback (unreachable: a stateful class always has
                            // the side-RNG) — deterministic diffusion, no jumps.
                            let mut sigma = if ln_sigma_prev.is_finite() {
                                crate::common::det_math::exp(ln_sigma_prev)
                            } else {
                                0.0
                            };
                            let mut jump = 0.0;
                            if let Some(rng) = idio_rng.as_mut() {
                                // Log-vol AR(1): ln σ_t = ln σ̄ + φ(ln σ_{t-1} − ln σ̄) + ξ·η.
                                let eta: f64 = rng.sample(StandardNormal);
                                let ln_next = if ln_sigma_bar.is_finite() {
                                    ln_sigma_bar
                                        + vol_persistence * (ln_sigma_prev - ln_sigma_bar)
                                        + vol_of_vol * eta
                                } else {
                                    f64::NEG_INFINITY
                                };
                                sigma = if ln_next.is_finite() {
                                    crate::common::det_math::exp(ln_next)
                                } else {
                                    0.0
                                };
                                runtime[idx] = ClassRuntime::LogVol(ln_next);
                                // Compound-Poisson jumps (idiosyncratic).
                                if let Some(pois) = jump_poisson {
                                    let n = pois.sample(rng) as u64;
                                    for _ in 0..n {
                                        let s: f64 = rng.sample(StandardNormal);
                                        jump += jump_mean + jump_vol * s;
                                    }
                                }
                            }
                            // Diffusion uses the rate-correlated normal z[z_index].
                            let d = (mu - 0.5 * sigma * sigma) * dt + sigma * sqrt_dt * z[*z_index];
                            crate::common::det_math::exp(d + jump) - 1.0
                        }
                    };
                    out.push((compiled.class(), ret));
                }
                Some(out)
            };

            // Credit spread: stochastic OAS when configured, else flat passthrough.
            let credit_spread = match (
                self.config.credit.as_ref(),
                credit_rng.as_mut(),
                credit_idio_scale,
            ) {
                (Some(model), Some(rng), Some(idio_scale)) => {
                    let er = model.excess_return();
                    let eta: f64 = StandardNormal.sample(rng);
                    let beta = er.rate_beta;
                    // z[0] is the (unit-variance) rate level-factor normal.
                    let eps = beta * z[0] + idio_scale * eta;
                    let m = er.step(credit_oas, eps, dt);
                    credit_oas = m.oas;
                    m.oas
                }
                _ => self.config.credit_spread,
            };

            months.push(GeneratedMonth {
                month,
                risk_free_rate,
                credit_spread,
                yield_curve,
                equity_return,
                asset_class_returns,
                factor_values: r,
                derived: Vec::new(),
            });
        }

        GeneratedScenario {
            scenario_index,
            months,
        }
    }

    /// Access the config (e.g., for re-calibration).
    pub fn config(&self) -> &ScenarioConfig {
        &self.config
    }

    /// Pre-`MATH-6` unoptimized single-scenario reference generator for 0-ULP
    /// bit-identity verification across `libSystem` (macOS) and `glibc` (Linux):
    /// evaluates `cir::build_yield_curve` from scratch every month, allocates
    /// heap `vec![0.0; dim]` draw/correlated buffers per month, runs the full
    /// `0..dim` Cholesky inner loop, constructs `Poisson::new` per month, and
    /// unconditionally clones `yield_curve`.
    #[cfg(test)]
    fn generate_single_unoptimized_ref(&self, id: u32) -> GeneratedScenario {
        let mut rng = scenario_rng(self.config.seed, STREAM_MAIN, id);
        let dt = 1.0 / 12.0;
        let dim = self.cholesky_l.nrows();

        let build_curve_ref = |factors: &[CirFactor; 3], r: &[f64; 3]| -> Vec<(u32, f64)> {
            match &self.config.curve_construction {
                CurveConstruction::Independent => {
                    cir::build_yield_curve(factors, r, &self.config.tenors)
                }
                CurveConstruction::FactorLoadings { lambda } => {
                    cir::build_yield_curve_loaded(r, &self.config.tenors, *lambda)
                }
            }
        };

        let mut r = self.config.initial_factors;
        let mut factors = self.factors.clone();
        let mut mrp_history: Vec<f64> = Vec::new();
        let mut equity_level = self
            .config
            .equity
            .as_ref()
            .map(|eq| eq.initial_value)
            .unwrap_or(1.0);

        let mut prev_yield_curve = if self
            .classes
            .iter()
            .any(|c| matches!(c, CompiledClass::Duration { .. }))
        {
            Some(build_curve_ref(&factors, &self.config.initial_factors))
        } else {
            None
        };

        let mut idio_rng: Option<ChaCha12Rng> = self
            .classes
            .iter()
            .any(|c| c.is_stateful())
            .then(|| scenario_rng(self.config.seed, STREAM_IDIOSYNCRATIC, id));
        let mut runtime: Vec<ClassRuntime> =
            self.classes.iter().map(|c| c.initial_runtime()).collect();

        let mut credit_rng: Option<ChaCha12Rng> = self
            .config
            .credit
            .as_ref()
            .map(|_| scenario_rng(self.config.seed, STREAM_CREDIT, id));
        let mut credit_oas: f64 = self
            .config
            .credit
            .as_ref()
            .map(|c| c.excess_return().oas0)
            .unwrap_or(0.0);

        let mut months = Vec::with_capacity(self.config.projection_months as usize);

        for month in 0..self.config.projection_months {
            let mut epsilon = vec![0.0; dim];
            for e in &mut epsilon {
                *e = StandardNormal.sample(&mut rng);
            }

            let mut z = vec![0.0; dim];
            for (i, z_i) in z.iter_mut().enumerate() {
                *z_i = (0..dim).map(|j| self.cholesky_l[(i, j)] * epsilon[j]).sum();
            }

            let level_floor = self.config.floor.level_floor(factors[0].theta);
            for i in 0..3 {
                let floor = if i == 0 { level_floor } else { 0.0 };
                r[i] = factors[i].step_floored(r[i], dt, z[i], floor);
            }

            let risk_free_rate = self.short_rate_for(&r);
            let yield_curve = build_curve_ref(&factors, &r);

            if let Some(mr) = &self.config.mean_reversion {
                let mrp_rate = yield_at_closest_tenor(&yield_curve, mr.mrp_tenor_months);
                mrp_history.push(mrp_rate);
                factors[mr.target_factor].theta = mr.blended_mrp(&mrp_history);
            }

            let equity_return = self.equity.as_ref().map(|eq| {
                let ret = match self.config.measure {
                    Measure::RealWorld => eq.monthly_return(dt, z[3]),
                    Measure::RiskNeutral => eq.monthly_return_with_drift(dt, z[3], risk_free_rate),
                };
                equity_level *= 1.0 + ret;
                ret
            });

            let asset_class_returns = if self.classes.is_empty() {
                None
            } else {
                let mut out = Vec::with_capacity(self.classes.len());
                for (idx, compiled) in self.classes.iter().enumerate() {
                    let ret = match compiled {
                        CompiledClass::Gbm {
                            process, z_index, ..
                        } => match self.config.measure {
                            Measure::RealWorld => process.monthly_return(dt, z[*z_index]),
                            Measure::RiskNeutral => {
                                process.monthly_return_with_drift(dt, z[*z_index], risk_free_rate)
                            }
                        },
                        CompiledClass::ShortRate { .. } => {
                            crate::common::det_math::pow(1.0 + risk_free_rate, dt) - 1.0
                        }
                        CompiledClass::Duration { years, .. } => {
                            let target_tenor = (*years * 12.0).round() as u32;
                            let prev = prev_yield_curve
                                .as_ref()
                                .map(|c| yield_at_closest_tenor(c, target_tenor))
                                .unwrap_or(0.0);
                            let curr = yield_at_closest_tenor(&yield_curve, target_tenor);
                            let delta = curr - prev;
                            prev * dt - years * delta
                        }
                        CompiledClass::RegimeSwitching {
                            low,
                            high,
                            p_low_to_high,
                            p_high_to_low,
                            z_index,
                            ..
                        } => {
                            let regime = match runtime[idx] {
                                ClassRuntime::Regime(rg) => rg,
                                _ => Regime::Low,
                            };
                            let process = match regime {
                                Regime::Low => low,
                                Regime::High => high,
                            };
                            let ret = process.monthly_return(dt, z[*z_index]);
                            if let Some(rng) = idio_rng.as_mut() {
                                let u: f64 = rng.random();
                                let next = match regime {
                                    Regime::Low if u < *p_low_to_high => Regime::High,
                                    Regime::High if u < *p_high_to_low => Regime::Low,
                                    keep => keep,
                                };
                                runtime[idx] = ClassRuntime::Regime(next);
                            }
                            ret
                        }
                        CompiledClass::StochasticVolJumps {
                            mu,
                            ln_sigma_bar,
                            vol_persistence,
                            vol_of_vol,
                            jump_mean,
                            jump_vol,
                            z_index,
                            ..
                        } => {
                            let jump_intensity = self
                                .config
                                .asset_classes
                                .as_ref()
                                .and_then(|ac| ac.classes.get(idx))
                                .and_then(|spec| match &spec.model {
                                    AssetClassReturnModel::StochasticVolJumps {
                                        jump_intensity,
                                        ..
                                    } => Some(*jump_intensity),
                                    _ => None,
                                })
                                .unwrap_or(0.0);
                            let ln_sigma_prev = match runtime[idx] {
                                ClassRuntime::LogVol(v) => v,
                                _ => *ln_sigma_bar,
                            };
                            let mut sigma = if ln_sigma_prev.is_finite() {
                                crate::common::det_math::exp(ln_sigma_prev)
                            } else {
                                0.0
                            };
                            let mut jump = 0.0;
                            if let Some(rng) = idio_rng.as_mut() {
                                let eta: f64 = rng.sample(StandardNormal);
                                let ln_next = if ln_sigma_bar.is_finite() {
                                    ln_sigma_bar
                                        + vol_persistence * (ln_sigma_prev - ln_sigma_bar)
                                        + vol_of_vol * eta
                                } else {
                                    f64::NEG_INFINITY
                                };
                                sigma = if ln_next.is_finite() {
                                    crate::common::det_math::exp(ln_next)
                                } else {
                                    0.0
                                };
                                runtime[idx] = ClassRuntime::LogVol(ln_next);
                                if jump_intensity > 0.0
                                    && let Ok(pois) = Poisson::new(jump_intensity * dt)
                                {
                                    let n = pois.sample(rng) as u64;
                                    for _ in 0..n {
                                        let s: f64 = rng.sample(StandardNormal);
                                        jump += jump_mean + jump_vol * s;
                                    }
                                }
                            }
                            let d =
                                (mu - 0.5 * sigma * sigma) * dt + sigma * dt.sqrt() * z[*z_index];
                            crate::common::det_math::exp(d + jump) - 1.0
                        }
                    };
                    out.push((compiled.class(), ret));
                }
                Some(out)
            };

            let credit_spread = match (self.config.credit.as_ref(), credit_rng.as_mut()) {
                (Some(model), Some(rng)) => {
                    let er = model.excess_return();
                    let eta: f64 = StandardNormal.sample(rng);
                    let beta = er.rate_beta;
                    let eps = beta * z[0] + (1.0 - beta * beta).max(0.0).sqrt() * eta;
                    let m = er.step(credit_oas, eps, dt);
                    credit_oas = m.oas;
                    m.oas
                }
                _ => self.config.credit_spread,
            };

            months.push(GeneratedMonth {
                month,
                risk_free_rate,
                credit_spread,
                yield_curve: yield_curve.clone(),
                equity_return,
                asset_class_returns,
                factor_values: r,
                derived: Vec::new(),
            });

            if prev_yield_curve.is_some() {
                prev_yield_curve = Some(yield_curve);
            }
        }

        GeneratedScenario {
            scenario_index: id,
            months,
        }
    }
}

/// Load a `ScenarioConfig` from a TOML file and generate its scenario set
/// (engine-scenario-registry PR-3). The loader lives here (not in the engine
/// binary) because `actuarial-math` carries the `toml` dependency and owns the
/// 3-factor CIR generator. Deterministic per the config's `seed`.
pub fn load_cir_set(
    path: &std::path::Path,
) -> crate::error::ActuarialResult<Vec<GeneratedScenario>> {
    let content = std::fs::read_to_string(path)?;
    parse_cir_set(&content, &format!("{path:?}"))
}

/// Parse a `ScenarioConfig` TOML string and generate its scenario set.
pub fn parse_cir_set(
    content: &str,
    label: &str,
) -> crate::error::ActuarialResult<Vec<GeneratedScenario>> {
    use crate::error::ActuarialError;
    let config = parse_scenario_config(content, label)?;
    let generator = ScenarioGenerator::new(config)
        .map_err(|e| ActuarialError::Validation(format!("CIR scenario config {label}: {e}")))?;
    Ok(generator.generate())
}

/// Load a `ScenarioConfig` from a TOML file (without generating). Used as the
/// stochastic inner-loop scenario template (VUL/VM-21). Lives here because
/// `actuarial-math` carries the `toml` dependency.
pub fn load_scenario_config(
    path: &std::path::Path,
) -> crate::error::ActuarialResult<ScenarioConfig> {
    let content = std::fs::read_to_string(path)?;
    parse_scenario_config(&content, &format!("{path:?}"))
}

/// Parse a `ScenarioConfig` from a TOML string (without generating).
pub fn parse_scenario_config(
    content: &str,
    label: &str,
) -> crate::error::ActuarialResult<ScenarioConfig> {
    use crate::error::ActuarialError;
    toml::from_str(content)
        .map_err(|e| ActuarialError::Validation(format!("scenario config {label}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::config::{
        CirFactorParams, CurveConstruction, EquityParams, FloorMode, MeanReversionConfig,
    };

    #[test]
    fn factor_loadings_curve_and_short_rate_consistent() {
        let mut cfg = test_config();
        cfg.curve_construction = CurveConstruction::FactorLoadings { lambda: 2.0 };
        cfg.projection_months = 120;
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(0);
        assert_eq!(s.months.len(), 120);
        for m in &s.months {
            assert_eq!(m.yield_curve.len(), 6);
            // Loaded short rate = level + slope (β0 + β1), curvature has 0 loading.
            assert!((m.risk_free_rate - (m.factor_values[0] + m.factor_values[1])).abs() < 1e-12);
        }
    }

    #[test]
    fn goes_style_prescribed_generates_end_to_end() {
        // PR-4 compose smoke (REQ-041): DynamicFractional floor + dynamic MRP +
        // FactorLoadings all active together via the prescribed config.
        let g = ScenarioGenerator::new(ScenarioConfig::goes_style_prescribed()).unwrap();
        let s = g.generate_single(0);
        assert_eq!(s.months.len(), 360);
        assert!(s.months.iter().all(|m| m.risk_free_rate.is_finite()));
        assert!(
            s.months
                .iter()
                .all(|m| m.yield_curve.iter().all(|(_, r)| r.is_finite()))
        );
        // Deterministic.
        let s2 = g.generate_single(0);
        for (a, b) in s.months.iter().zip(&s2.months) {
            assert_eq!(a.factor_values, b.factor_values);
        }
    }

    #[test]
    fn factor_loadings_is_deterministic() {
        let cfg = || {
            let mut c = test_config();
            c.curve_construction = CurveConstruction::FactorLoadings { lambda: 1.5 };
            c
        };
        let a = ScenarioGenerator::new(cfg()).unwrap().generate_single(1);
        let b = ScenarioGenerator::new(cfg()).unwrap().generate_single(1);
        for (m1, m2) in a.months.iter().zip(&b.months) {
            assert_eq!(m1.yield_curve, m2.yield_curve);
        }
    }

    /// A config with MRP enabled and short windows so the target moves within the
    /// horizon.
    fn mrp_config() -> ScenarioConfig {
        let mut cfg = test_config();
        cfg.seed = 99;
        cfg.projection_months = 360;
        cfg.mean_reversion = Some(MeanReversionConfig {
            long_window_months: 120,
            medium_window_months: 36,
            short_window_months: 12,
            min_mrp: 0.0,
            max_mrp: 0.2,
            ..Default::default()
        });
        cfg
    }

    #[test]
    fn mean_reversion_changes_path_vs_static_theta() {
        let mut base = mrp_config();
        base.mean_reversion = None;
        let s_static = ScenarioGenerator::new(base).unwrap().generate_single(0);
        let s_mrp = ScenarioGenerator::new(mrp_config())
            .unwrap()
            .generate_single(0);
        // Month 0 is identical (theta not yet retargeted); later months diverge.
        assert_eq!(
            s_static.months[0].factor_values,
            s_mrp.months[0].factor_values
        );
        let diverges = s_static
            .months
            .iter()
            .zip(&s_mrp.months)
            .any(|(a, b)| a.risk_free_rate != b.risk_free_rate);
        assert!(diverges, "dynamic MRP should change the rate path");
    }

    #[test]
    fn mean_reversion_path_is_deterministic() {
        let a = ScenarioGenerator::new(mrp_config())
            .unwrap()
            .generate_single(2);
        let b = ScenarioGenerator::new(mrp_config())
            .unwrap()
            .generate_single(2);
        for (m1, m2) in a.months.iter().zip(&b.months) {
            assert_eq!(m1.factor_values, m2.factor_values);
            assert_eq!(m1.risk_free_rate, m2.risk_free_rate);
        }
    }

    #[test]
    fn mean_reversion_respects_clamp_bounds() {
        // Tight clamp: the retargeted theta (and thus the level factor's pull)
        // stays inside [min_mrp, max_mrp]; the long-run level cannot escape it.
        let mut cfg = mrp_config();
        cfg.mean_reversion = Some(MeanReversionConfig {
            long_window_months: 12,
            medium_window_months: 6,
            short_window_months: 3,
            min_mrp: 0.02,
            max_mrp: 0.04,
            ..Default::default()
        });
        // Generator must still build and run cleanly with MRP + clamp.
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(1);
        assert_eq!(s.months.len(), 360);
    }

    /// A config whose level factor (high vol, low level) frequently breaches zero,
    /// so floor behavior is observable. Feller is intentionally violated (warning).
    fn negative_capable_config(floor: FloorMode) -> ScenarioConfig {
        let mut cfg = test_config();
        cfg.factors[0] = CirFactorParams {
            kappa: 0.05,
            theta: 0.005,
            sigma: 0.03,
        };
        cfg.initial_factors = [0.005, 0.001, 0.0];
        cfg.seed = 123;
        cfg.projection_months = 360;
        cfg.floor = floor;
        cfg
    }

    #[test]
    fn full_truncation_floors_level_at_zero() {
        // NFR-001 invariant: default floor keeps the level factor non-negative.
        let g = ScenarioGenerator::new(negative_capable_config(FloorMode::FullTruncation)).unwrap();
        for i in 0..80 {
            for m in &g.generate_single(i).months {
                assert!(
                    m.factor_values[0] >= 0.0,
                    "FullTruncation breached 0: {}",
                    m.factor_values[0]
                );
            }
        }
    }

    #[test]
    fn shifted_floor_admits_negative_level_factor() {
        let shift = -0.02;
        let g =
            ScenarioGenerator::new(negative_capable_config(FloorMode::Shifted { shift })).unwrap();
        let mut saw_negative = false;
        for i in 0..80 {
            for m in &g.generate_single(i).months {
                assert!(
                    m.factor_values[0] >= shift - 1e-9,
                    "breached floor: {}",
                    m.factor_values[0]
                );
                if m.factor_values[0] < 0.0 {
                    saw_negative = true;
                }
            }
        }
        assert!(
            saw_negative,
            "Shifted floor should admit a negative level factor"
        );
    }

    #[test]
    fn shifted_negative_floor_seeds_inner_loop_from_negative_factor_values() {
        let shift = -0.02;
        let outer_cfg = negative_capable_config(FloorMode::Shifted { shift });
        let outer = ScenarioGenerator::new(outer_cfg.clone()).unwrap();

        let mut min_factors = outer_cfg.initial_factors;
        for i in 0..80 {
            for m in &outer.generate_single(i).months {
                if m.factor_values[0] < min_factors[0] {
                    min_factors = m.factor_values;
                }
            }
        }
        assert!(min_factors[0] < 0.0, "expected negative factor_values[0]");

        // Seed inner-loop generator directly from the negative outer factor_values.
        let mut inner_cfg = outer_cfg.clone();
        inner_cfg.initial_factors = min_factors;
        inner_cfg.projection_months = 12;
        inner_cfg.num_scenarios = 4;
        let inner = ScenarioGenerator::new(inner_cfg).unwrap();
        let path = inner.generate_single(0);
        assert_eq!(path.months.len(), 12);

        // DynamicFractional also accepts negative initial_factors[0], while
        // FullTruncation (even with FactorLoadings) and initial_factors[1..] stay >= 0.0.
        let mut dyn_cfg = negative_capable_config(FloorMode::DynamicFractional { fraction: -2.0 });
        dyn_cfg.initial_factors = min_factors;
        assert!(ScenarioGenerator::new(dyn_cfg.clone()).is_ok());

        dyn_cfg.initial_factors = [0.005, -0.001, 0.0];
        assert!(dyn_cfg.validate().is_err());

        let mut below_shift = outer_cfg.clone();
        below_shift.initial_factors = [shift - 1e-4, 0.001, 0.0];
        assert!(below_shift.validate().is_err());

        let mut full_trunc_loadings = negative_capable_config(FloorMode::FullTruncation);
        full_trunc_loadings.curve_construction =
            crate::scenario::config::CurveConstruction::FactorLoadings { lambda: 2.0 };
        full_trunc_loadings.initial_factors = min_factors;
        assert!(full_trunc_loadings.validate().is_err());
    }

    #[test]
    fn dynamic_fractional_floor_admits_negative_level_factor() {
        // fraction = -2.0 of theta = 0.005 -> floor = -0.01.
        let g = ScenarioGenerator::new(negative_capable_config(FloorMode::DynamicFractional {
            fraction: -2.0,
        }))
        .unwrap();
        let floor = -2.0 * 0.005;
        let mut saw_negative = false;
        for i in 0..80 {
            for m in &g.generate_single(i).months {
                assert!(m.factor_values[0] >= floor - 1e-9);
                if m.factor_values[0] < 0.0 {
                    saw_negative = true;
                }
            }
        }
        assert!(
            saw_negative,
            "DynamicFractional floor should admit negative rates"
        );
    }

    #[test]
    fn floored_path_is_deterministic() {
        let cfg = || negative_capable_config(FloorMode::Shifted { shift: -0.02 });
        let a = ScenarioGenerator::new(cfg()).unwrap().generate_single(5);
        let b = ScenarioGenerator::new(cfg()).unwrap().generate_single(5);
        for (m1, m2) in a.months.iter().zip(&b.months) {
            assert_eq!(m1.factor_values, m2.factor_values);
            assert_eq!(m1.risk_free_rate, m2.risk_free_rate);
        }
    }

    fn test_config() -> ScenarioConfig {
        ScenarioConfig {
            factors: [
                CirFactorParams {
                    kappa: 0.1,
                    theta: 0.03,
                    sigma: 0.02,
                },
                CirFactorParams {
                    kappa: 0.5,
                    theta: 0.01,
                    sigma: 0.01,
                },
                CirFactorParams {
                    kappa: 1.0,
                    theta: 0.005,
                    sigma: 0.005,
                },
            ],
            correlation: [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]],
            initial_factors: [0.03, 0.01, 0.005],
            equity: None,
            asset_classes: None,
            credit_spread: 0.01,
            projection_months: 360,
            num_scenarios: 100,
            seed: 42,
            tenors: ScenarioConfig::standard_tenors(),
            floor: Default::default(),
            mean_reversion: None,
            curve_construction: Default::default(),
            credit: None,
            measure: Measure::RealWorld,
        }
    }

    #[test]
    fn test_deterministic_seeding() {
        let r#gen = ScenarioGenerator::new(test_config()).unwrap();
        let s1 = r#gen.generate_single(0);
        let s2 = r#gen.generate_single(0);
        assert_eq!(s1.months.len(), s2.months.len());
        for (m1, m2) in s1.months.iter().zip(s2.months.iter()) {
            assert!(
                (m1.risk_free_rate - m2.risk_free_rate).abs() < 1e-15,
                "Same seed must produce identical output"
            );
        }
    }

    #[test]
    fn test_different_seeds_differ() {
        let r#gen = ScenarioGenerator::new(test_config()).unwrap();
        let s1 = r#gen.generate_single(0);
        let s2 = r#gen.generate_single(1);
        // At least one month should differ
        let differs = s1
            .months
            .iter()
            .zip(s2.months.iter())
            .any(|(m1, m2)| (m1.risk_free_rate - m2.risk_free_rate).abs() > 1e-10);
        assert!(
            differs,
            "Different scenario indices should produce different paths"
        );
    }

    #[test]
    fn test_non_negative_factors() {
        let r#gen = ScenarioGenerator::new(test_config()).unwrap();
        let scenarios = r#gen.generate();
        for s in &scenarios {
            for m in &s.months {
                for (i, &f) in m.factor_values.iter().enumerate() {
                    assert!(
                        f >= 0.0,
                        "Factor {} must be non-negative at month {} scenario {}: got {}",
                        i,
                        m.month,
                        s.scenario_index,
                        f
                    );
                }
            }
        }
    }

    #[test]
    fn test_correct_scenario_count() {
        let mut cfg = test_config();
        cfg.num_scenarios = 10;
        cfg.projection_months = 12;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let scenarios = r#gen.generate();
        assert_eq!(scenarios.len(), 10);
        for s in &scenarios {
            assert_eq!(s.months.len(), 12);
        }
    }

    #[test]
    fn test_yield_curve_tenors_match() {
        let r#gen = ScenarioGenerator::new(test_config()).unwrap();
        let s = r#gen.generate_single(0);
        let expected_tenors = ScenarioConfig::standard_tenors();
        for m in &s.months {
            let tenors: Vec<u32> = m.yield_curve.iter().map(|(t, _)| *t).collect();
            assert_eq!(tenors, expected_tenors);
        }
    }

    #[test]
    fn test_mean_reversion() {
        // With many scenarios, average short rate should be near sum of thetas
        let mut cfg = test_config();
        cfg.num_scenarios = 1000;
        cfg.projection_months = 120; // 10 years
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let scenarios = r#gen.generate();

        // Average the last month's short rate across all scenarios
        let avg_rate: f64 = scenarios
            .iter()
            .map(|s| s.months.last().unwrap().risk_free_rate)
            .sum::<f64>()
            / scenarios.len() as f64;

        // Sum of thetas = 0.03 + 0.01 + 0.005 = 0.045
        // Annualized = exp(0.045) - 1 ≈ 0.04603
        let theta_sum_annualized = (0.045_f64).exp() - 1.0;
        assert!(
            (avg_rate - theta_sum_annualized).abs() < 0.01,
            "Average rate {:.4} should be near theta sum {:.4}",
            avg_rate,
            theta_sum_annualized
        );
    }

    #[test]
    fn test_with_equity() {
        let mut cfg = test_config();
        cfg.num_scenarios = 5;
        cfg.projection_months = 12;
        cfg.equity = Some(EquityParams {
            mu: 0.08,
            sigma: 0.16,
            initial_value: 1.0,
            correlation_with_factors: [-0.2, 0.0, 0.0],
        });
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let scenarios = r#gen.generate();
        for s in &scenarios {
            for m in &s.months {
                assert!(
                    m.equity_return.is_some(),
                    "Equity return should be present when configured"
                );
                assert!(m.equity_return.unwrap().is_finite());
            }
        }
    }

    #[test]
    fn test_no_equity_when_not_configured() {
        let r#gen = ScenarioGenerator::new(test_config()).unwrap();
        let s = r#gen.generate_single(0);
        for m in &s.months {
            assert!(m.equity_return.is_none());
        }
    }

    // ─────────────────────────────────────────────────────────────────
    //  Multi-asset-class equity (Slice 1)
    // ─────────────────────────────────────────────────────────────────

    fn multi_class_config() -> ScenarioConfig {
        use crate::scenario::AssetClass;
        use crate::scenario::equity_classes::{
            AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig,
        };

        let mut cfg = test_config();
        cfg.equity = None;
        cfg.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    correlation_with_factors: [-0.2, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::InternationalEquity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.07,
                        sigma: 0.18,
                    },
                    correlation_with_factors: [-0.15, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::RealEstate,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.06,
                        sigma: 0.14,
                    },
                    correlation_with_factors: [-0.1, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![
                vec![1.0, 0.7, 0.4],
                vec![0.7, 1.0, 0.3],
                vec![0.4, 0.3, 1.0],
            ],
        });
        cfg
    }

    #[test]
    fn multi_class_emits_per_class_returns_each_month() {
        let mut cfg = multi_class_config();
        cfg.num_scenarios = 3;
        cfg.projection_months = 24;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let scenarios = r#gen.generate();
        for s in &scenarios {
            for m in &s.months {
                assert!(
                    m.equity_return.is_none(),
                    "single-equity field must be None when asset_classes is used"
                );
                let per_class = m
                    .asset_class_returns
                    .as_ref()
                    .expect("asset_class_returns should be populated");
                assert_eq!(per_class.len(), 3);
                for (_, r) in per_class {
                    assert!(r.is_finite());
                }
            }
        }
    }

    #[test]
    fn multi_class_returns_in_declaration_order() {
        use crate::scenario::AssetClass;
        let mut cfg = multi_class_config();
        cfg.num_scenarios = 1;
        cfg.projection_months = 3;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let s = r#gen.generate_single(0);
        for m in &s.months {
            let per_class = m.asset_class_returns.as_ref().unwrap();
            assert_eq!(per_class[0].0, AssetClass::Equity);
            assert_eq!(per_class[1].0, AssetClass::InternationalEquity);
            assert_eq!(per_class[2].0, AssetClass::RealEstate);
        }
    }

    #[test]
    fn multi_class_drift_matches_gbm_mu() {
        // With many scenarios, the cumulative log-return mean should
        // drift toward (μ - σ²/2) · T per class. Use a relaxed bound
        // so test stays stable across RNG.
        use crate::scenario::AssetClass;
        let mut cfg = multi_class_config();
        cfg.num_scenarios = 500;
        cfg.projection_months = 120;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let scenarios = r#gen.generate();

        let mut equity_log_terminal = 0.0;
        for s in &scenarios {
            let mut log_level = 0.0;
            for m in &s.months {
                let r = m
                    .asset_class_returns
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|(c, _)| *c == AssetClass::Equity)
                    .map(|(_, r)| *r)
                    .unwrap();
                log_level += (1.0 + r).ln();
            }
            equity_log_terminal += log_level;
        }
        let mean_log_terminal = equity_log_terminal / scenarios.len() as f64;
        // Expected: (μ - σ²/2) · T = (0.08 - 0.0128) · 10 = 0.672
        let expected = (0.08 - 0.5 * 0.16 * 0.16) * 10.0;
        assert!(
            (mean_log_terminal - expected).abs() < 0.05,
            "Mean log-terminal {:.4} should be near {:.4}",
            mean_log_terminal,
            expected
        );
    }

    #[test]
    fn multi_class_correlation_emerges_in_returns() {
        // Pair Equity and International with strong positive correlation;
        // sample correlation across many months should track the input.
        use crate::scenario::AssetClass;
        let mut cfg = multi_class_config();
        cfg.num_scenarios = 1;
        cfg.projection_months = 5_000;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let s = r#gen.generate_single(0);

        let xs: Vec<f64> = s
            .months
            .iter()
            .map(|m| {
                m.asset_class_returns
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|(c, _)| *c == AssetClass::Equity)
                    .map(|(_, r)| *r)
                    .unwrap()
            })
            .collect();
        let ys: Vec<f64> = s
            .months
            .iter()
            .map(|m| {
                m.asset_class_returns
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|(c, _)| *c == AssetClass::InternationalEquity)
                    .map(|(_, r)| *r)
                    .unwrap()
            })
            .collect();

        let n = xs.len() as f64;
        let mx = xs.iter().sum::<f64>() / n;
        let my = ys.iter().sum::<f64>() / n;
        let cov: f64 = xs
            .iter()
            .zip(&ys)
            .map(|(x, y)| (x - mx) * (y - my))
            .sum::<f64>()
            / n;
        let vx: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum::<f64>() / n;
        let vy: f64 = ys.iter().map(|y| (y - my).powi(2)).sum::<f64>() / n;
        let corr = cov / (vx.sqrt() * vy.sqrt());
        // Configured correlation is 0.7. Sampling tolerance:
        assert!(
            (corr - 0.7).abs() < 0.05,
            "Sample correlation {:.3} should be near 0.7",
            corr
        );
    }

    #[test]
    fn multi_class_equity_and_classes_cannot_coexist() {
        let mut cfg = multi_class_config();
        cfg.equity = Some(EquityParams {
            mu: 0.08,
            sigma: 0.16,
            initial_value: 1.0,
            correlation_with_factors: [-0.2, 0.0, 0.0],
        });
        assert!(ScenarioGenerator::new(cfg).is_err());
    }

    #[test]
    fn vul_return_assumption_bridge_round_trip() {
        use crate::scenario::AssetClass;
        use crate::scenario::VulReturnAssumption;
        use crate::scenario::equity_classes::vul_return_assumption_from_scenario;

        let mut cfg = multi_class_config();
        cfg.num_scenarios = 1;
        cfg.projection_months = 6;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let s = r#gen.generate_single(0);

        let mut allocations = std::collections::HashMap::new();
        allocations.insert(AssetClass::Equity, 0.6);
        allocations.insert(AssetClass::InternationalEquity, 0.3);
        allocations.insert(AssetClass::RealEstate, 0.1);

        let assumption = vul_return_assumption_from_scenario(&s, allocations);
        match &assumption {
            VulReturnAssumption::Scenario {
                allocations,
                return_series,
            } => {
                assert_eq!(allocations.len(), 3);
                for (class, series) in return_series {
                    assert_eq!(series.len(), 6, "series for {class:?} should have 6 months");
                }
            }
            _ => panic!("expected Scenario variant"),
        }

        // Engine consumption must produce a finite weighted return per month.
        for month in 1..=6 {
            let r = assumption.weighted_monthly_return(month).unwrap();
            assert!(r.is_finite());
        }
    }

    // ─────────────────────────────────────────────────────────────────
    //  Rate-derived asset classes (Slice 2)
    // ─────────────────────────────────────────────────────────────────

    fn rate_derived_only_config() -> ScenarioConfig {
        use crate::scenario::AssetClass;
        use crate::scenario::equity_classes::{
            AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig, RateDerivedKind,
        };

        let mut cfg = test_config();
        cfg.equity = None;
        cfg.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::MoneyMarket,
                    model: AssetClassReturnModel::RateDerived {
                        kind: RateDerivedKind::ShortRate,
                    },
                    correlation_with_factors: [0.0, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::FixedIncome,
                    model: AssetClassReturnModel::RateDerived {
                        kind: RateDerivedKind::Duration { years: 5.0 },
                    },
                    correlation_with_factors: [0.0, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![], // No GBM classes → empty matrix
        });
        cfg
    }

    #[test]
    fn rate_derived_only_validates_with_empty_class_correlations() {
        let cfg = rate_derived_only_config();
        ScenarioGenerator::new(cfg).unwrap();
    }

    #[test]
    fn short_rate_class_tracks_short_rate_each_month() {
        use crate::scenario::AssetClass;
        let mut cfg = rate_derived_only_config();
        cfg.num_scenarios = 1;
        cfg.projection_months = 24;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let s = r#gen.generate_single(0);
        let dt = 1.0 / 12.0;
        for m in &s.months {
            let per_class = m.asset_class_returns.as_ref().unwrap();
            let mm = per_class
                .iter()
                .find(|(c, _)| *c == AssetClass::MoneyMarket)
                .unwrap()
                .1;
            let expected = (1.0 + m.risk_free_rate).powf(dt) - 1.0;
            assert!(
                (mm - expected).abs() < 1e-12,
                "MoneyMarket return {mm} should equal short-rate accrual {expected}"
            );
        }
    }

    #[test]
    fn duration_return_strongly_anticorrelated_with_yield_change() {
        use crate::scenario::AssetClass;
        // Carry (y · dt) can flip the sign of the return on small Δy
        // moves; the robust check is that duration return is strongly
        // negatively correlated with Δy across many sampled months.
        let mut cfg = rate_derived_only_config();
        cfg.num_scenarios = 50;
        cfg.projection_months = 60;
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let scenarios = r#gen.generate();

        let target_tenor = 60u32; // closest to 5y duration
        let mut deltas: Vec<f64> = Vec::new();
        let mut returns: Vec<f64> = Vec::new();
        for s in &scenarios {
            let mut prev_yield = yield_at_closest_tenor(
                &cir::build_yield_curve(
                    &r#gen.factors,
                    &r#gen.config.initial_factors,
                    &r#gen.config.tenors,
                ),
                target_tenor,
            );
            for m in &s.months {
                let curr_yield = yield_at_closest_tenor(&m.yield_curve, target_tenor);
                let dur_ret = m
                    .asset_class_returns
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|(c, _)| *c == AssetClass::FixedIncome)
                    .unwrap()
                    .1;
                deltas.push(curr_yield - prev_yield);
                returns.push(dur_ret);
                prev_yield = curr_yield;
            }
        }

        let n = deltas.len() as f64;
        let mx = deltas.iter().sum::<f64>() / n;
        let my = returns.iter().sum::<f64>() / n;
        let cov: f64 = deltas
            .iter()
            .zip(&returns)
            .map(|(x, y)| (x - mx) * (y - my))
            .sum::<f64>()
            / n;
        let vx: f64 = deltas.iter().map(|x| (x - mx).powi(2)).sum::<f64>() / n;
        let vy: f64 = returns.iter().map(|y| (y - my).powi(2)).sum::<f64>() / n;
        let corr = cov / (vx.sqrt() * vy.sqrt());
        // Mathematically: r = y_prev · dt − D · Δy, so corr(r, Δy) ≈ −1
        // (carry contribution is small relative to the duration term).
        assert!(
            corr < -0.95,
            "Duration return should be strongly anticorrelated with Δy — got {corr:.3}"
        );
    }

    #[test]
    fn mixed_gbm_and_rate_derived_preserves_declaration_order() {
        use crate::scenario::AssetClass;
        use crate::scenario::equity_classes::{
            AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig, RateDerivedKind,
        };

        let mut cfg = test_config();
        cfg.equity = None;
        cfg.num_scenarios = 1;
        cfg.projection_months = 6;
        cfg.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::MoneyMarket,
                    model: AssetClassReturnModel::RateDerived {
                        kind: RateDerivedKind::ShortRate,
                    },
                    correlation_with_factors: [0.0, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    correlation_with_factors: [-0.2, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::FixedIncome,
                    model: AssetClassReturnModel::RateDerived {
                        kind: RateDerivedKind::Duration { years: 5.0 },
                    },
                    correlation_with_factors: [0.0, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            // One GBM class → 1×1 matrix
            class_correlations: vec![vec![1.0]],
        });
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let s = r#gen.generate_single(0);
        for m in &s.months {
            let per_class = m.asset_class_returns.as_ref().unwrap();
            assert_eq!(per_class.len(), 3);
            assert_eq!(per_class[0].0, AssetClass::MoneyMarket);
            assert_eq!(per_class[1].0, AssetClass::Equity);
            assert_eq!(per_class[2].0, AssetClass::FixedIncome);
            for (_, r) in per_class {
                assert!(r.is_finite());
            }
        }
    }

    #[test]
    fn validates_negative_duration_years() {
        use crate::scenario::AssetClass;
        use crate::scenario::equity_classes::{
            AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig, RateDerivedKind,
        };

        let mut cfg = test_config();
        cfg.equity = None;
        cfg.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![AssetClassSpec {
                class: AssetClass::FixedIncome,
                model: AssetClassReturnModel::RateDerived {
                    kind: RateDerivedKind::Duration { years: -1.0 },
                },
                correlation_with_factors: [0.0, 0.0, 0.0],
                initial_value: 1.0,
            }],
            class_correlations: vec![],
        });
        assert!(ScenarioGenerator::new(cfg).is_err());
    }

    // ─────────────────────────────────────────────────────────────────
    //  RSLN-2 RegimeSwitching (esg-equity-regimes S4, PR-1)
    // ─────────────────────────────────────────────────────────────────

    fn single_class_config(model: AssetClassReturnModel) -> ScenarioConfig {
        use crate::scenario::AssetClass;
        use crate::scenario::equity_classes::{AssetClassSpec, MultiAssetClassConfig};
        let mut cfg = test_config();
        cfg.equity = None;
        cfg.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![AssetClassSpec {
                class: AssetClass::Equity,
                model,
                correlation_with_factors: [-0.2, 0.0, 0.0],
                initial_value: 1.0,
            }],
            class_correlations: vec![vec![1.0]],
        });
        cfg
    }

    fn first_class_returns(s: &GeneratedScenario) -> Vec<f64> {
        s.months
            .iter()
            .map(|m| m.asset_class_returns.as_ref().unwrap()[0].1)
            .collect()
    }

    /// Wiring proof + NFR-001 indexing guard: a `RegimeSwitching` class pinned to
    /// the low regime (`p = 0`, `initial_regime = Low`) draws the *same*
    /// rate-correlated `z` slot as a `Gbm { mu_low, sigma_low }` class, so its
    /// returns are bit-for-bit identical under the same seed. (The idiosyncratic
    /// side-RNG used for the no-op transition does not perturb the correlated
    /// stream.)
    #[test]
    fn rsln_degenerate_p_zero_matches_gbm_class() {
        use crate::scenario::equity_classes::Regime;
        let (mu, sigma) = (0.08, 0.16);
        let gbm = single_class_config(AssetClassReturnModel::Gbm { mu, sigma });
        let rsln = single_class_config(AssetClassReturnModel::RegimeSwitching {
            mu_low: mu,
            sigma_low: sigma,
            mu_high: -0.5, // irrelevant — never entered
            sigma_high: 0.99,
            p_low_to_high: 0.0,
            p_high_to_low: 0.0,
            initial_regime: Regime::Low,
        });
        let g = ScenarioGenerator::new(gbm).unwrap().generate_single(7);
        let r = ScenarioGenerator::new(rsln).unwrap().generate_single(7);
        let (gr, rr) = (first_class_returns(&g), first_class_returns(&r));
        assert_eq!(gr.len(), rr.len());
        for (a, b) in gr.iter().zip(rr.iter()) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "RSLN(p=0,Low) must equal GBM exactly"
            );
        }
    }

    /// Long-run regime occupancy matches the stationary distribution
    /// `P(High) = p_LH / (p_LH + p_HL)`. With both sigmas = 0 the monthly return
    /// reveals the regime deterministically, so occupancy is observable.
    #[test]
    fn rsln_regime_occupancy_matches_stationary() {
        use crate::scenario::equity_classes::Regime;
        let (p_lh, p_hl) = (0.05, 0.15);
        let mut cfg = single_class_config(AssetClassReturnModel::RegimeSwitching {
            mu_low: 0.0,
            sigma_low: 0.0,
            mu_high: 0.5,
            sigma_high: 0.0,
            p_low_to_high: p_lh,
            p_high_to_low: p_hl,
            initial_regime: Regime::Low,
        });
        cfg.projection_months = 8000;
        cfg.num_scenarios = 1;
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(0);
        let ret_high = (0.5 / 12.0_f64).exp() - 1.0;
        let high = first_class_returns(&s)
            .iter()
            .filter(|&&r| (r - ret_high).abs() < ret_high / 2.0)
            .count();
        let frac = high as f64 / 8000.0;
        let stationary = p_lh / (p_lh + p_hl); // 0.25
        assert!(
            (frac - stationary).abs() < 0.05,
            "High-regime occupancy {frac} should be ≈ {stationary}"
        );
    }

    fn excess_kurtosis(xs: &[f64]) -> f64 {
        let n = xs.len() as f64;
        let mean = xs.iter().sum::<f64>() / n;
        let m2 = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
        let m4 = xs.iter().map(|x| (x - mean).powi(4)).sum::<f64>() / n;
        m4 / (m2 * m2) - 3.0
    }

    /// RSLN-2 (a mixture of two log-normals) has fatter tails — higher excess
    /// kurtosis of log-returns — than a single GBM at the blended volatility.
    #[test]
    fn rsln_fatter_tails_than_matched_gbm() {
        use crate::scenario::equity_classes::Regime;
        let months = 12_000;
        let rsln = {
            let mut c = single_class_config(AssetClassReturnModel::RegimeSwitching {
                mu_low: 0.0,
                sigma_low: 0.10,
                mu_high: 0.0,
                sigma_high: 0.40,
                p_low_to_high: 0.10,
                p_high_to_low: 0.10,
                initial_regime: Regime::Low,
            });
            c.projection_months = months;
            c.num_scenarios = 1;
            c
        };
        // Blended vol: sqrt(0.5·0.10² + 0.5·0.40²) ≈ 0.2915.
        let gbm = {
            let mut c = single_class_config(AssetClassReturnModel::Gbm {
                mu: 0.0,
                sigma: 0.2915,
            });
            c.projection_months = months;
            c.num_scenarios = 1;
            c
        };
        let logret = |s: &GeneratedScenario| -> Vec<f64> {
            first_class_returns(s)
                .iter()
                .map(|r| (1.0 + r).ln())
                .collect()
        };
        let k_rsln = excess_kurtosis(&logret(
            &ScenarioGenerator::new(rsln).unwrap().generate_single(0),
        ));
        let k_gbm = excess_kurtosis(&logret(
            &ScenarioGenerator::new(gbm).unwrap().generate_single(0),
        ));
        assert!(
            k_rsln > k_gbm + 0.2,
            "RSLN excess kurtosis {k_rsln} should exceed GBM {k_gbm} by a clear margin"
        );
    }

    /// A config containing a stateful (RSLN) class stays deterministic: same
    /// seed → bit-identical returns (NFR-002), including the idiosyncratic stream.
    #[test]
    fn rsln_determinism() {
        use crate::scenario::equity_classes::Regime;
        let cfg = single_class_config(AssetClassReturnModel::RegimeSwitching {
            mu_low: 0.06,
            sigma_low: 0.12,
            mu_high: -0.10,
            sigma_high: 0.35,
            p_low_to_high: 0.08,
            p_high_to_low: 0.20,
            initial_regime: Regime::Low,
        });
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let a = first_class_returns(&r#gen.generate_single(3));
        let b = first_class_returns(&r#gen.generate_single(3));
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.to_bits(), y.to_bits());
        }
    }

    /// A GBM + RSLN config (two correlated-diffusion classes) emits both classes
    /// every month in declaration order, finite.
    #[test]
    fn mixed_gbm_and_regime_emit_both_in_order() {
        use crate::scenario::AssetClass;
        use crate::scenario::equity_classes::{AssetClassSpec, MultiAssetClassConfig, Regime};
        let mut cfg = test_config();
        cfg.equity = None;
        cfg.projection_months = 24;
        cfg.num_scenarios = 1;
        cfg.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    correlation_with_factors: [-0.2, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::InternationalEquity,
                    model: AssetClassReturnModel::RegimeSwitching {
                        mu_low: 0.07,
                        sigma_low: 0.14,
                        mu_high: -0.06,
                        sigma_high: 0.32,
                        p_low_to_high: 0.10,
                        p_high_to_low: 0.20,
                        initial_regime: Regime::Low,
                    },
                    correlation_with_factors: [-0.15, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![vec![1.0, 0.5], vec![0.5, 1.0]],
        });
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(0);
        for m in &s.months {
            let per = m.asset_class_returns.as_ref().unwrap();
            assert_eq!(per.len(), 2);
            assert_eq!(per[0].0, AssetClass::Equity);
            assert_eq!(per[1].0, AssetClass::InternationalEquity);
            assert!(per[0].1.is_finite() && per[1].1.is_finite());
        }
    }

    // ─────────────────────────────────────────────────────────────────
    //  StochasticVolJumps (esg-equity-regimes S4, PR-2)
    // ─────────────────────────────────────────────────────────────────

    /// Wiring proof: with no jumps and no vol-of-vol, a `StochasticVolJumps`
    /// class is a GBM at `sigma_bar` against the same rate-correlated `z` slot,
    /// so its returns match a `Gbm { mu, sigma_bar }` class to within the
    /// log/exp round-trip on σ̄ (the idiosyncratic vol draw doesn't perturb the
    /// correlated stream).
    #[test]
    fn svjumps_degenerate_matches_gbm_class() {
        let (mu, sigma) = (0.05, 0.20);
        let gbm = single_class_config(AssetClassReturnModel::Gbm { mu, sigma });
        let svj = single_class_config(AssetClassReturnModel::StochasticVolJumps {
            mu,
            sigma_bar: sigma,
            vol_persistence: 0.9,
            vol_of_vol: 0.0,     // constant vol
            jump_intensity: 0.0, // no jumps
            jump_mean: 0.0,
            jump_vol: 0.0,
        });
        let g = ScenarioGenerator::new(gbm).unwrap().generate_single(5);
        let v = ScenarioGenerator::new(svj).unwrap().generate_single(5);
        let (gr, vr) = (first_class_returns(&g), first_class_returns(&v));
        assert_eq!(gr.len(), vr.len());
        for (a, b) in gr.iter().zip(vr.iter()) {
            assert!(
                (a - b).abs() < 1e-9,
                "SVJumps(λ=0,ξ=0) {b} should ≈ GBM {a}"
            );
        }
    }

    fn lag1_autocorr(xs: &[f64]) -> f64 {
        let n = xs.len() as f64;
        let mean = xs.iter().sum::<f64>() / n;
        let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
        let cov = xs
            .array_windows()
            .map(|&[a, b]| (a - mean) * (b - mean))
            .sum::<f64>()
            / (n - 1.0);
        cov / var
    }

    /// Volatility clustering: persistent stochastic vol (no jumps) produces
    /// positive lag-1 autocorrelation of |log-return|. (ASOP-56 stylized fact)
    #[test]
    fn svjumps_volatility_clustering() {
        let mut cfg = single_class_config(AssetClassReturnModel::StochasticVolJumps {
            mu: 0.0,
            sigma_bar: 0.18,
            vol_persistence: 0.95,
            vol_of_vol: 0.15,
            jump_intensity: 0.0,
            jump_mean: 0.0,
            jump_vol: 0.0,
        });
        cfg.projection_months = 20_000;
        cfg.num_scenarios = 1;
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(0);
        let abs_logret: Vec<f64> = first_class_returns(&s)
            .iter()
            .map(|r| (1.0 + r).ln().abs())
            .collect();
        let acf1 = lag1_autocorr(&abs_logret);
        assert!(
            acf1 > 0.05,
            "|log-return| lag-1 autocorrelation {acf1} should be clearly positive"
        );
    }

    /// Realized jump frequency matches the configured intensity: with tight,
    /// large jumps and a small constant diffusion vol, exceedances of a
    /// diffusion-implausible threshold ≈ the expected number of jump-months
    /// `N·(1 − e^{−λ·dt})`.
    #[test]
    fn svjumps_jump_frequency_matches_intensity() {
        let lambda = 2.0;
        let mut cfg = single_class_config(AssetClassReturnModel::StochasticVolJumps {
            mu: 0.0,
            sigma_bar: 0.05, // monthly diffusion sd ≈ 0.0144
            vol_persistence: 0.0,
            vol_of_vol: 0.0, // constant vol → diffusion never near 0.10
            jump_intensity: lambda,
            jump_mean: -0.20, // large, tight crash jumps
            jump_vol: 0.05,
        });
        let months = 12_000u32;
        cfg.projection_months = months;
        cfg.num_scenarios = 1;
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(0);
        let exceed = first_class_returns(&s)
            .iter()
            .filter(|r| (1.0 + **r).ln().abs() > 0.10)
            .count() as f64;
        let dt = 1.0 / 12.0;
        let expected_jump_months = months as f64 * (1.0 - (-lambda * dt).exp());
        let rel = (exceed - expected_jump_months).abs() / expected_jump_months;
        assert!(
            rel < 0.10,
            "jump-month exceedances {exceed} should be ≈ {expected_jump_months} (rel {rel})"
        );
    }

    /// Heavier tails than a matched constant-vol GBM (vol-of-vol + jumps inflate
    /// kurtosis). (ASOP-56 stylized fact)
    #[test]
    fn svjumps_heavier_tails_than_gbm() {
        let months = 15_000;
        let svj = {
            let mut c = single_class_config(AssetClassReturnModel::StochasticVolJumps {
                mu: 0.0,
                sigma_bar: 0.15,
                vol_persistence: 0.90,
                vol_of_vol: 0.30,
                jump_intensity: 1.0,
                jump_mean: 0.0,
                jump_vol: 0.10,
            });
            c.projection_months = months;
            c.num_scenarios = 1;
            c
        };
        let gbm = {
            let mut c = single_class_config(AssetClassReturnModel::Gbm {
                mu: 0.0,
                sigma: 0.15,
            });
            c.projection_months = months;
            c.num_scenarios = 1;
            c
        };
        let logret = |s: &GeneratedScenario| -> Vec<f64> {
            first_class_returns(s)
                .iter()
                .map(|r| (1.0 + r).ln())
                .collect()
        };
        let k_svj = excess_kurtosis(&logret(
            &ScenarioGenerator::new(svj).unwrap().generate_single(0),
        ));
        let k_gbm = excess_kurtosis(&logret(
            &ScenarioGenerator::new(gbm).unwrap().generate_single(0),
        ));
        assert!(
            k_svj > k_gbm + 0.5,
            "SVJumps excess kurtosis {k_svj} should exceed GBM {k_gbm} by a clear margin"
        );
    }

    /// A config containing a stochastic-vol-with-jumps class stays deterministic:
    /// same seed → bit-identical returns, including the idiosyncratic stream
    /// (vol shocks + Poisson jumps). (NFR-002)
    #[test]
    fn svjumps_determinism() {
        let cfg = single_class_config(AssetClassReturnModel::StochasticVolJumps {
            mu: 0.05,
            sigma_bar: 0.18,
            vol_persistence: 0.92,
            vol_of_vol: 0.40,
            jump_intensity: 1.5,
            jump_mean: -0.04,
            jump_vol: 0.12,
        });
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let a = first_class_returns(&r#gen.generate_single(2));
        let b = first_class_returns(&r#gen.generate_single(2));
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.to_bits(), y.to_bits());
        }
    }

    // ─────────────────────────────────────────────────────────────────
    //  Prescribed preset compose smoke test (esg-equity-regimes S4, PR-3)
    // ─────────────────────────────────────────────────────────────────

    /// An illustrative 4-class equity-regime preset mixing RSLN-2,
    /// StochasticVolJumps, GBM, and a rate-derived class correlated to the rate
    /// factors — loads, validates, generates finite returns for all four classes
    /// in declaration order, and feeds a VUL allocation through the strict bridge
    /// end-to-end.
    #[test]
    fn equity_regimes_2025_preset_composes_and_feeds_vul_bridge() {
        use crate::scenario::AssetClass;
        use crate::scenario::VulReturnAssumption;
        use crate::scenario::equity_classes::vul_return_assumption_from_scenario_strict;
        use std::collections::HashMap;

        const EQUITY_REGIMES_TOML: &str = r#"
correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]
initial_factors = [0.03, 0.01, 0.005]
credit_spread = 0.01
projection_months = 120
num_scenarios = 4
seed = 42
tenors = [3, 12, 24, 60, 120, 360]

[[factors]]
kappa = 0.1
theta = 0.03
sigma = 0.02

[[factors]]
kappa = 0.5
theta = 0.01
sigma = 0.01

[[factors]]
kappa = 1.0
theta = 0.005
sigma = 0.005

[asset_classes]
class_correlations = [[1.0, 0.55, 0.7], [0.55, 1.0, 0.45], [0.7, 0.45, 1.0]]

[[asset_classes.classes]]
class = "Equity"
correlation_with_factors = [-0.2, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.RegimeSwitching]
mu_low = 0.09
sigma_low = 0.12
mu_high = -0.1
sigma_high = 0.28
p_low_to_high = 0.06
p_high_to_low = 0.22
initial_regime = "low"

[[asset_classes.classes]]
class = "Alternatives"
correlation_with_factors = [-0.1, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.StochasticVolJumps]
mu = 0.07
sigma_bar = 0.16
vol_persistence = 0.9
vol_of_vol = 0.15
jump_intensity = 0.8
jump_mean = -0.04
jump_vol = 0.1

[[asset_classes.classes]]
class = "InternationalEquity"
correlation_with_factors = [-0.15, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.Gbm]
mu = 0.075
sigma = 0.18

[[asset_classes.classes]]
class = "MoneyMarket"
correlation_with_factors = [0.0, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.RateDerived]
kind = "ShortRate"

[floor]
mode = "full_truncation"

[curve_construction]
mode = "independent"
"#;
        let cfg: ScenarioConfig = toml::from_str(EQUITY_REGIMES_TOML).unwrap();

        let r#gen = ScenarioGenerator::new(cfg).expect("preset must validate + compile");
        let scenario = r#gen.generate_single(0);

        // All four classes emit, in declaration order, finite every month.
        let order = [
            AssetClass::Equity,
            AssetClass::Alternatives,
            AssetClass::InternationalEquity,
            AssetClass::MoneyMarket,
        ];
        for m in &scenario.months {
            let per = m.asset_class_returns.as_ref().expect("per-class returns");
            assert_eq!(per.len(), 4);
            for (i, expected) in order.iter().enumerate() {
                assert_eq!(per[i].0, *expected);
                assert!(
                    per[i].1.is_finite(),
                    "class {expected:?} return must be finite"
                );
            }
        }

        // Feed a VUL allocation across all four classes through the strict bridge.
        let allocations: HashMap<AssetClass, f64> = [
            (AssetClass::Equity, 0.4),
            (AssetClass::Alternatives, 0.2),
            (AssetClass::InternationalEquity, 0.3),
            (AssetClass::MoneyMarket, 0.1),
        ]
        .into_iter()
        .collect();
        let assumption = vul_return_assumption_from_scenario_strict(&scenario, allocations)
            .expect("strict VUL bridge must accept the preset scenario");
        match assumption {
            VulReturnAssumption::Scenario { return_series, .. } => {
                assert_eq!(return_series.len(), 4);
                for series in return_series.values() {
                    assert_eq!(series.len(), scenario.months.len());
                    assert!(series.iter().all(|r| r.is_finite()));
                }
            }
            _ => panic!("expected Scenario assumption"),
        }
    }

    // ─────────────────────────────────────────────────────────────────
    //  Stochastic credit integration seam (esg-stochastic-credit S5, PR-2)
    // ─────────────────────────────────────────────────────────────────

    fn credit_cfg(rate_beta: f64) -> crate::scenario::credit::CreditModelConfig {
        use crate::scenario::credit::{CreditModelConfig, ExcessReturnConfig};
        CreditModelConfig::ExcessReturn(ExcessReturnConfig {
            kappa: 0.20,
            theta: 0.02,
            sigma: 0.05,
            oas0: 0.03,
            spread_duration: 5.0,
            loss_fraction: 0.20,
            rate_beta,
        })
    }

    fn pearson(xs: &[f64], ys: &[f64]) -> f64 {
        let n = xs.len() as f64;
        let mx = xs.iter().sum::<f64>() / n;
        let my = ys.iter().sum::<f64>() / n;
        let mut cov = 0.0;
        let mut vx = 0.0;
        let mut vy = 0.0;
        for (x, y) in xs.iter().zip(ys.iter()) {
            cov += (x - mx) * (y - my);
            vx += (x - mx).powi(2);
            vy += (y - my).powi(2);
        }
        cov / (vx.sqrt() * vy.sqrt())
    }

    #[test]
    fn credit_off_is_flat_on_drives_spread() {
        let mut off = test_config();
        off.projection_months = 240;
        let s_off = ScenarioGenerator::new(off).unwrap().generate_single(0);
        assert!(s_off.months.iter().all(|m| m.credit_spread == 0.01)); // flat config value

        let mut on = test_config();
        on.projection_months = 240;
        on.credit = Some(credit_cfg(-0.3));
        let s_on = ScenarioGenerator::new(on).unwrap().generate_single(0);
        assert!(s_on.months.iter().all(|m| m.credit_spread >= 0.0)); // positivity
        let first = s_on.months[0].credit_spread;
        assert!(
            s_on.months.iter().any(|m| m.credit_spread != first),
            "stochastic OAS should vary month-to-month"
        );
    }

    #[test]
    fn credit_does_not_perturb_rate_or_equity_paths() {
        // NFR-001 / non-interference: turning credit ON changes ONLY credit_spread;
        // the rate factors, yield curves, and short rates are bit-identical because
        // the credit innovation is drawn from a separate stream.
        let mut base = test_config();
        base.projection_months = 360;
        let none = ScenarioGenerator::new(base.clone())
            .unwrap()
            .generate_single(3);
        let mut withc = base;
        withc.credit = Some(credit_cfg(-0.5));
        let onc = ScenarioGenerator::new(withc).unwrap().generate_single(3);
        assert_eq!(none.months.len(), onc.months.len());
        for (a, b) in none.months.iter().zip(onc.months.iter()) {
            assert_eq!(a.risk_free_rate.to_bits(), b.risk_free_rate.to_bits());
            assert_eq!(a.factor_values, b.factor_values);
            assert_eq!(a.yield_curve, b.yield_curve);
            // credit_spread differs (flat 0.01 vs stochastic OAS).
        }
    }

    #[test]
    fn credit_on_is_deterministic() {
        let mut cfg = test_config();
        cfg.projection_months = 120;
        cfg.credit = Some(credit_cfg(-0.4));
        let r#gen = ScenarioGenerator::new(cfg).unwrap();
        let a = r#gen.generate_single(2);
        let b = r#gen.generate_single(2);
        for (x, y) in a.months.iter().zip(b.months.iter()) {
            assert_eq!(x.credit_spread.to_bits(), y.credit_spread.to_bits());
        }
    }

    #[test]
    fn flight_to_quality_negative_correlation() {
        // With rate_beta < 0, the credit-spread change is negatively correlated
        // with the level-factor change (rates down ⇒ spreads widen).
        let mut cfg = test_config();
        cfg.projection_months = 12_000;
        cfg.num_scenarios = 1;
        cfg.credit = Some(credit_cfg(-0.85));
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(0);
        let d_spread: Vec<f64> = s
            .months
            .array_windows()
            .map(|[a, b]| b.credit_spread - a.credit_spread)
            .collect();
        let d_level: Vec<f64> = s
            .months
            .array_windows()
            .map(|[a, b]| b.factor_values[0] - a.factor_values[0])
            .collect();
        let corr = pearson(&d_spread, &d_level);
        assert!(
            corr < -0.05,
            "ΔOAS vs Δlevel correlation {corr} should be negative (flight-to-quality)"
        );
    }

    /// An illustrative credit preset loads + validates, drives a finite/positive
    /// `credit_spread` through the Model-A integration seam, and produces valid
    /// (absorbing-default) Model-B migration paths.
    #[test]
    fn credit_2025_preset_composes_both_models() {
        use crate::scenario::credit::{
            CreditModelConfig, CreditPreset, CreditRating, simulate_migration,
        };
        const CREDIT_PRESET_TOML: &str = r#"
[excess_return]
kappa = 0.25
theta = 0.015
sigma = 0.04
oas0 = 0.02
spread_duration = 5.0
loss_fraction = 0.25
rate_beta = -0.35

[migration]
generator = [
  [-0.1201, 0.12,    0.0,    0.0,    0.0,    0.0,    0.0,    0.0001],
  [ 0.06,  -0.1804,  0.12,   0.0,    0.0,    0.0,    0.0,    0.0004],
  [ 0.0,    0.06,   -0.181,  0.12,   0.0,    0.0,    0.0,    0.001 ],
  [ 0.0,    0.0,     0.06,  -0.184,  0.12,   0.0,    0.0,    0.004 ],
  [ 0.0,    0.0,     0.0,    0.06,  -0.192,  0.12,   0.0,    0.012 ],
  [ 0.0,    0.0,     0.0,    0.0,    0.06,  -0.23,   0.12,   0.05  ],
  [ 0.0,    0.0,     0.0,    0.0,    0.0,    0.06,  -0.21,   0.15  ],
  [ 0.0,    0.0,     0.0,    0.0,    0.0,    0.0,    0.0,    0.0   ],
]
rating_spreads = [0.005, 0.008, 0.012, 0.018, 0.035, 0.07, 0.14, 0.35]

[migration.modulator]
kappa_m = 0.5
sigma_m = 0.2
jump_intensity = 0.5
jump_mean = 0.6
jump_vol = 0.3
"#;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), CREDIT_PRESET_TOML).unwrap();
        let preset = CreditPreset::load(tmp.path()).expect("preset loads + validates");

        // Model A via the integration seam → GeneratedMonth.credit_spread.
        let mut cfg = test_config();
        cfg.projection_months = 120;
        cfg.credit = Some(CreditModelConfig::ExcessReturn(
            preset.excess_return.clone(),
        ));
        let s = ScenarioGenerator::new(cfg).unwrap().generate_single(0);
        assert!(
            s.months
                .iter()
                .all(|m| m.credit_spread.is_finite() && m.credit_spread >= 0.0)
        );
        let first = s.months[0].credit_spread;
        assert!(s.months.iter().any(|m| m.credit_spread != first));

        // Model B standalone → valid migration paths (default absorbing).
        let initial = vec![
            CreditRating::A,
            CreditRating::Baa,
            CreditRating::Ba,
            CreditRating::B,
        ];
        let scen = simulate_migration(&preset.migration, &initial, 1, 0, 120);
        assert_eq!(scen.names.len(), 4);
        for path in &scen.names {
            assert_eq!(path.months.len(), 120);
            let mut defaulted = false;
            for &r in &path.months {
                if defaulted {
                    assert_eq!(r, CreditRating::Default);
                }
                if r.is_default() {
                    defaulted = true;
                }
            }
        }
    }

    // ─────────────────────────────────────────────────────────────────
    //  Risk-neutral measure (esg-risk-neutral S6, PR-1)
    // ─────────────────────────────────────────────────────────────────

    fn equity_config(measure: Measure) -> ScenarioConfig {
        use crate::scenario::config::EquityParams;
        let mut cfg = test_config();
        cfg.equity = Some(EquityParams {
            mu: 0.07,
            sigma: 0.18,
            initial_value: 1.0,
            correlation_with_factors: [-0.2, 0.0, 0.0],
        });
        cfg.measure = measure;
        cfg
    }

    /// Under the risk-neutral measure ONLY the equity drift changes: the rate
    /// factors, short rates, and yield curves are bit-identical to RealWorld
    /// (the measure does not touch the rate draws), while equity returns differ.
    #[test]
    fn risk_neutral_measure_only_changes_equity_drift() {
        let rw = ScenarioGenerator::new(equity_config(Measure::RealWorld))
            .unwrap()
            .generate_single(4);
        let rn = ScenarioGenerator::new(equity_config(Measure::RiskNeutral))
            .unwrap()
            .generate_single(4);
        let mut equity_differs = false;
        for (a, b) in rw.months.iter().zip(rn.months.iter()) {
            assert_eq!(a.risk_free_rate.to_bits(), b.risk_free_rate.to_bits());
            assert_eq!(a.factor_values, b.factor_values);
            assert_eq!(a.yield_curve, b.yield_curve);
            if a.equity_return.unwrap().to_bits() != b.equity_return.unwrap().to_bits() {
                equity_differs = true;
            }
        }
        assert!(
            equity_differs,
            "risk-neutral drift should change equity returns"
        );
    }

    #[test]
    fn risk_neutral_rejects_non_gbm_equity() {
        let mut cfg = single_class_config(AssetClassReturnModel::RegimeSwitching {
            mu_low: 0.08,
            sigma_low: 0.12,
            mu_high: -0.05,
            sigma_high: 0.30,
            p_low_to_high: 0.05,
            p_high_to_low: 0.20,
            initial_regime: Regime::Low,
        });
        cfg.measure = Measure::RiskNeutral;
        assert!(ScenarioGenerator::new(cfg).is_err());
    }

    #[test]
    fn risk_neutral_equity_martingale_holds() {
        use crate::scenario::equity_martingale_test;
        let mut cfg = equity_config(Measure::RiskNeutral);
        cfg.projection_months = 12;
        cfg.num_scenarios = 20_000;
        let scen = ScenarioGenerator::new(cfg).unwrap().generate();
        let report = equity_martingale_test(&scen);
        assert!(
            report.rel_error < 0.01,
            "equity martingale E[DF·S_T] = {} (target 1.0), rel_error {}",
            report.empirical,
            report.rel_error
        );
    }

    /// An illustrative Q-mode preset loads, validates, generates finite equity
    /// returns, and is market-consistent (the discounted equity index is a
    /// martingale, E^Q[DF·S_T] ≈ 1).
    #[test]
    fn risk_neutral_2025_preset_loads_and_is_market_consistent() {
        use crate::scenario::{config::Measure, equity_martingale_test};
        const RISK_NEUTRAL_TOML: &str = r#"
correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]
initial_factors = [0.03, 0.01, 0.005]
credit_spread = 0.01
projection_months = 12
num_scenarios = 20000
seed = 42
tenors = [3, 12, 24, 60, 120, 360]
measure = "risk_neutral"

[[factors]]
kappa = 0.1
theta = 0.03
sigma = 0.02

[[factors]]
kappa = 0.5
theta = 0.01
sigma = 0.01

[[factors]]
kappa = 1.0
theta = 0.005
sigma = 0.005

[equity]
mu = 0.06
sigma = 0.18
initial_value = 1.0
correlation_with_factors = [-0.2, 0.0, 0.0]

[floor]
mode = "full_truncation"

[curve_construction]
mode = "independent"
"#;
        let cfg: ScenarioConfig = toml::from_str(RISK_NEUTRAL_TOML).unwrap();
        assert_eq!(cfg.measure, Measure::RiskNeutral);
        let scen = ScenarioGenerator::new(cfg).unwrap().generate();
        assert!(scen.iter().all(|s| {
            s.months
                .iter()
                .all(|m| m.equity_return.unwrap().is_finite())
        }));
        let report = equity_martingale_test(&scen);
        assert!(
            report.rel_error < 0.01,
            "Q preset equity martingale E[DF·S_T] = {} (rel_error {})",
            report.empirical,
            report.rel_error
        );
    }

    /// MC payer-swaption price is finite/positive, and the Black implied vol
    /// backed out against the analytic today-curve forward/annuity is sane (a
    /// single-factor CIR gives one shape, not a calibrated surface).
    #[test]
    fn swaption_mc_and_black_implied_vol_sane() {
        use crate::scenario::{black_swaption_price, cir_zcb_prices, mc_swaption_price};
        let mut cfg = test_config();
        cfg.projection_months = 60;
        cfg.num_scenarios = 30_000;
        let expiry_months = 24u32; // 2y expiry
        let tenor_months = 36u32; // 3y swap, annual payments
        let n_pay = (tenor_months / 12) as usize;
        let e_years = expiry_months as f64 / 12.0;

        // Today's forward swap rate + annuity from the analytic ZCB curve.
        let mut tenors = vec![expiry_months];
        for i in 1..=n_pay {
            tenors.push(expiry_months + (i as u32) * 12);
        }
        let prices = cir_zcb_prices(&cfg, &tenors);
        let p = |tm: u32| prices.iter().find(|(t, _)| *t == tm).unwrap().1;
        let a0: f64 = (1..=n_pay)
            .map(|i| p(expiry_months + (i as u32) * 12))
            .sum();
        let f0 = (p(expiry_months) - p(expiry_months + (n_pay as u32) * 12)) / a0;
        let strike = f0; // ATM

        let scen = ScenarioGenerator::new(cfg).unwrap().generate();
        let mc = mc_swaption_price(&scen, expiry_months, tenor_months, strike);
        assert!(
            mc.is_finite() && mc > 0.0 && mc < a0,
            "MC swaption {mc} should be positive and below the annuity {a0}"
        );

        // Black is monotone in vol; back out the implied vol matching the MC price.
        assert!(
            black_swaption_price(f0, strike, 0.30, e_years, a0)
                > black_swaption_price(f0, strike, 0.05, e_years, a0)
        );
        let (mut lo, mut hi) = (1e-4, 5.0);
        for _ in 0..100 {
            let mid = 0.5 * (lo + hi);
            if black_swaption_price(f0, strike, mid, e_years, a0) < mc {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let iv = 0.5 * (lo + hi);
        assert!(
            iv.is_finite() && iv > 0.0 && iv < 2.0,
            "implied swaption vol {iv} should be sane"
        );
    }

    /// The simulated discount factors reprice the analytic CIR zero-coupon curve:
    /// `E[exp(−Σ r·dt)] ≈ P(0,T)` per tenor (the bond martingale / market-
    /// consistency check). Empirically the error is ~1bp (MC + Euler).
    #[test]
    fn bond_martingale_reprices_curve() {
        use crate::scenario::{bond_martingale_test, cir_zcb_prices};
        let mut cfg = test_config(); // 3-factor CIR, no equity
        cfg.projection_months = 120;
        cfg.num_scenarios = 30_000;
        let tenors = [12u32, 60, 120];
        let targets = cir_zcb_prices(&cfg, &tenors);
        let scen = ScenarioGenerator::new(cfg).unwrap().generate();
        let reports = bond_martingale_test(&scen, &targets);
        assert_eq!(reports.len(), 3);
        for rep in &reports {
            assert!(
                rep.rel_error < 0.005,
                "{} reprice rel_error {} too large (target {}, empirical {})",
                rep.label,
                rep.rel_error,
                rep.target,
                rep.empirical
            );
        }
    }

    #[test]
    fn mc_equity_option_matches_black_scholes() {
        use crate::scenario::{OptionKind, bs_call_price, mc_equity_option_price};
        // Flat short rate: zero factor vol + factors started at theta ⇒ constant r,
        // so the discrete monthly Q-GBM terminal is exactly the Black-Scholes
        // lognormal and MC → BS (MC error only).
        let mut cfg = equity_config(Measure::RiskNeutral);
        for f in cfg.factors.iter_mut() {
            f.sigma = 0.0;
        }
        cfg.initial_factors = [
            cfg.factors[0].theta,
            cfg.factors[1].theta,
            cfg.factors[2].theta,
        ];
        cfg.projection_months = 12;
        cfg.num_scenarios = 60_000;
        let sigma = cfg.equity.as_ref().unwrap().sigma;
        let scen = ScenarioGenerator::new(cfg).unwrap().generate();
        let r = scen[0].months[0].risk_free_rate;
        assert!(
            scen[0].months.iter().all(|m| m.risk_free_rate == r),
            "short rate must be flat"
        );
        let k = 1.0;
        let mc = mc_equity_option_price(&scen, k, 12, OptionKind::Call);
        let bs = bs_call_price(1.0, k, r, sigma, 1.0);
        assert!(
            (mc - bs).abs() < 0.004,
            "MC option {mc} should match Black-Scholes {bs}"
        );
    }

    #[test]
    fn esg_hotloop_precomputation_and_stack_buffers_are_zero_ulp_bit_identical() {
        use crate::scenario::AssetClass;
        use crate::scenario::equity_classes::{
            AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig, RateDerivedKind,
        };

        let assert_zero_ulp_vs_ref = |label: &str, cfg: ScenarioConfig| -> ScenarioGenerator {
            let g = ScenarioGenerator::new(cfg).unwrap();
            let optimized = g.generate();
            assert_eq!(
                optimized.len(),
                g.config.num_scenarios as usize,
                "{label}: scenario count"
            );
            for (idx, scen) in optimized.iter().enumerate() {
                let ref_scen = g.generate_single_unoptimized_ref(idx as u32);
                assert_eq!(
                    scen.scenario_index, ref_scen.scenario_index,
                    "{label}[{idx}]: scenario_index"
                );
                assert_eq!(
                    scen.months.len(),
                    ref_scen.months.len(),
                    "{label}[{idx}]: months len"
                );
                for (m_idx, (m, rm)) in scen.months.iter().zip(&ref_scen.months).enumerate() {
                    assert_eq!(m.month, rm.month, "{label}[{idx}][{m_idx}]: month");
                    assert_eq!(
                        m.risk_free_rate.to_bits(),
                        rm.risk_free_rate.to_bits(),
                        "{label}[{idx}][{m_idx}]: risk_free_rate"
                    );
                    assert_eq!(
                        m.credit_spread.to_bits(),
                        rm.credit_spread.to_bits(),
                        "{label}[{idx}][{m_idx}]: credit_spread"
                    );
                    for (fi, (fv, rfv)) in m.factor_values.iter().zip(&rm.factor_values).enumerate()
                    {
                        assert_eq!(
                            fv.to_bits(),
                            rfv.to_bits(),
                            "{label}[{idx}][{m_idx}]: factor_values[{fi}]"
                        );
                    }
                    assert_eq!(
                        m.yield_curve.len(),
                        rm.yield_curve.len(),
                        "{label}[{idx}][{m_idx}]: yield_curve len"
                    );
                    for ((t1, y1), (t2, y2)) in m.yield_curve.iter().zip(&rm.yield_curve) {
                        assert_eq!(t1, t2, "{label}[{idx}][{m_idx}]: yield_curve tenor");
                        assert_eq!(
                            y1.to_bits(),
                            y2.to_bits(),
                            "{label}[{idx}][{m_idx}]: yield_curve rate at tenor {t1}"
                        );
                    }
                    assert_eq!(
                        m.equity_return.map(f64::to_bits),
                        rm.equity_return.map(f64::to_bits),
                        "{label}[{idx}][{m_idx}]: equity_return"
                    );
                    match (&m.asset_class_returns, &rm.asset_class_returns) {
                        (None, None) => {}
                        (Some(ac), Some(rac)) => {
                            assert_eq!(
                                ac.len(),
                                rac.len(),
                                "{label}[{idx}][{m_idx}]: asset_class_returns len"
                            );
                            for ((c1, r1), (c2, r2)) in ac.iter().zip(rac) {
                                assert_eq!(c1, c2, "{label}[{idx}][{m_idx}]: asset_class");
                                assert_eq!(
                                    r1.to_bits(),
                                    r2.to_bits(),
                                    "{label}[{idx}][{m_idx}]: asset_class_return for {c1:?}"
                                );
                            }
                        }
                        (lhs, rhs) => panic!(
                            "{label}[{idx}][{m_idx}]: asset_class_returns presence mismatch: {lhs:?} vs {rhs:?}"
                        ),
                    }
                }
            }
            g
        };

        // Case 1: 3-factor + dynamic MRP (`target_factor = 1`, non-zero!) + Duration
        // + StochasticVolJumps + Gbm + stochastic credit spreads.
        let mut cfg_full = mrp_config();
        cfg_full.num_scenarios = 24;
        cfg_full.projection_months = 60;
        cfg_full.equity = None;
        cfg_full.mean_reversion.as_mut().unwrap().target_factor = 1;
        cfg_full.credit = Some(credit_cfg(-0.35));
        cfg_full.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::FixedIncome,
                    model: AssetClassReturnModel::RateDerived {
                        kind: RateDerivedKind::Duration { years: 6.5 },
                    },
                    correlation_with_factors: [0.0, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::StochasticVolJumps {
                        mu: 0.08,
                        sigma_bar: 0.16,
                        vol_persistence: 0.90,
                        vol_of_vol: 0.25,
                        jump_intensity: 1.8,
                        jump_mean: -0.04,
                        jump_vol: 0.06,
                    },
                    correlation_with_factors: [-0.20, 0.05, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::InternationalEquity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.07,
                        sigma: 0.18,
                    },
                    correlation_with_factors: [-0.15, 0.0, 0.05],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![vec![1.0, 0.65], vec![0.65, 1.0]],
        });

        // Case 2: `sigma < 1e-15` on both a static factor (`factors[0]`) and the
        // dynamic MRP `target_factor` (`factors[1]`).
        let mut cfg_low_sigma = cfg_full.clone();
        cfg_low_sigma.factors[0].sigma = 0.0;
        cfg_low_sigma.factors[1].sigma = 1e-16;

        // Case 3: No `Duration` class (`prev_yield_curve.is_none()` move path) +
        // dynamic MRP on `target_factor = 0`.
        let mut cfg_no_dur = cfg_full.clone();
        cfg_no_dur.mean_reversion.as_mut().unwrap().target_factor = 0;
        cfg_no_dur.asset_classes.as_mut().unwrap().classes.remove(0);

        // Case 4: `dim > 8` heap-fallback path (`3 + 6 = 9` correlated factors).
        let six_classes = [
            AssetClass::Equity,
            AssetClass::FixedIncome,
            AssetClass::Balanced,
            AssetClass::InternationalEquity,
            AssetClass::RealEstate,
            AssetClass::Alternatives,
        ];
        let mut corr = vec![vec![0.25; 6]; 6];
        for (i, row) in corr.iter_mut().enumerate() {
            row[i] = 1.0;
        }
        let mut cfg_heap = test_config();
        cfg_heap.equity = None;
        cfg_heap.projection_months = 24;
        cfg_heap.asset_classes = Some(MultiAssetClassConfig {
            classes: six_classes
                .iter()
                .map(|&c| AssetClassSpec {
                    class: c,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.06,
                        sigma: 0.14,
                    },
                    correlation_with_factors: [-0.10, 0.0, 0.0],
                    initial_value: 1.0,
                })
                .collect(),
            class_correlations: corr,
        });

        // Direct 0-ULP curve comparison against `cir::build_yield_curve` across
        // dynamic MRP trajectory (`target_factor = 1`).
        let g = assert_zero_ulp_vs_ref("cfg_full", cfg_full.clone());
        let scen = g.generate_single(0);
        let mut factors_ref = [
            CirFactor::from(&cfg_full.factors[0]),
            CirFactor::from(&cfg_full.factors[1]),
            CirFactor::from(&cfg_full.factors[2]),
        ];
        let mut mrp_hist = Vec::new();
        let mr = cfg_full.mean_reversion.as_ref().unwrap();
        for m in &scen.months {
            let ref_curve =
                cir::build_yield_curve(&factors_ref, &m.factor_values, &cfg_full.tenors);
            for ((t1, y1), (t2, y2)) in m.yield_curve.iter().zip(&ref_curve) {
                assert_eq!(t1, t2);
                assert_eq!(y1.to_bits(), y2.to_bits(), "0-ULP curve mismatch");
            }
            let mrp_rate = yield_at_closest_tenor(&ref_curve, mr.mrp_tenor_months);
            mrp_hist.push(mrp_rate);
            factors_ref[mr.target_factor].theta = mr.blended_mrp(&mrp_hist);
        }

        assert_zero_ulp_vs_ref("cfg_low_sigma", cfg_low_sigma);
        assert_zero_ulp_vs_ref("cfg_no_dur", cfg_no_dur);

        let g_heap = assert_zero_ulp_vs_ref("cfg_heap", cfg_heap);
        assert_eq!(g_heap.cholesky_l.nrows(), 9);
        let s_heap = g_heap.generate_single(0);
        assert_eq!(s_heap.months.len(), 24);
        assert!(
            s_heap
                .months
                .iter()
                .all(|m| m.asset_class_returns.as_ref().unwrap().len() == 6)
        );
    }

    /// `#321` (F1): adjacent seeds must not share scenario streams
    /// (`seed = 1, scenario_index = 1` vs `seed = 2, scenario_index = 0`).
    #[test]
    fn adjacent_seeds_do_not_share_scenario_streams() {
        let mut cfg1 = ScenarioConfig::goes_style_prescribed();
        cfg1.seed = 1;
        cfg1.projection_months = 24;
        let mut cfg2 = cfg1.clone();
        cfg2.seed = 2;

        let s1_idx1 = ScenarioGenerator::new(cfg1).unwrap().generate_single(1);
        let s2_idx0 = ScenarioGenerator::new(cfg2).unwrap().generate_single(0);

        // Under the old `seed + index` scheme these two paths were bit-identical.
        let diffs = s1_idx1
            .months
            .iter()
            .zip(&s2_idx0.months)
            .filter(|(a, b)| a.risk_free_rate.to_bits() != b.risk_free_rate.to_bits())
            .count();
        assert!(
            diffs > 0,
            "adjacent seeds (seed=1, idx=1) and (seed=2, idx=0) must produce distinct streams"
        );
    }
}
