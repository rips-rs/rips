//! Prescribed VM-20 scenarios (esg-vm20-prescribed S3).
//!
//! Generates the prescribed VM-20 scenario artifacts the existing reserve-recipe
//! mechanics already consume (the SET Ratio Test gate, the named-scenario
//! fan-out): **Scenario 12** (the Deterministic Reserve scenario) here in PR-1,
//! and the 16 Stochastic Exclusion Test scenarios in PR-2. Every path is an
//! ordinary [`GeneratedScenario`], registered by name in a `ScenarioRegistry`.
//!
//! # Scenario 12 (Deterministic Reserve)
//!
//! A single deterministic path whose monthly yield curve grades **each tenor
//! linearly** from an observable starting curve (month 0) to a prescribed
//! *ultimate* curve over a transition period (default 120 months), holding the
//! ultimate curve thereafter, with a prescribed constant (≈ 4%) equity return.
//!
//! The ultimate curve is either supplied explicitly ([`UltimateCurve::Explicit`])
//! or built from the observable nodes via Smith-Wilson UFR extrapolation
//! ([`UltimateCurve::SmithWilson`], S1) — the latter grades the *illiquid long
//! end* toward the UFR while the liquid range is reproduced ≈ observable.
//!
//! # Limitations (ASOP-56)
//!
//! - **Illustrative defaults.** The numeric inputs here are configurable and
//!   illustrative — **not** the verbatim NAIC Valuation Manual prescribed tables.
//!   Supply the official observable/ultimate curves and equity rate for
//!   production.
//! - **IUL / Scenario-12 paradox.** Scenario 12 prescribes a *single
//!   deterministic* ~4% equity path. For most products that is adequate, but for
//!   **indexed UL** the credited rate is an *option* on the equity index — a
//!   floor (often 0%) plus a cap or participation rate. The value of that option
//!   comes from **dispersion**: across many paths, the floor truncates the
//!   downside while the cap is exercised on the upside, so the *expected* index
//!   credit exceeds what a single mid-path return implies. A lone deterministic
//!   ~4% path credits roughly `min(4%·par, cap)` every year and never exercises
//!   the floor-vs-cap asymmetry, so it **systematically under-credits** the
//!   policy. Lower credits → lower account value → in some designs a *higher*
//!   reserve, in others (where the credit funds guarantees) a *lower* DR — the
//!   sign is product-specific, but the deterministic DR is **not** a faithful
//!   economic measure for IUL.
//!
//!   This is not corrected here (Scenario 12 is prescribed). The protection is
//!   structural: the **Stochastic Reserve** leg — which fans out over many equity
//!   paths and so *does* capture the index optionality — together with the
//!   reported-reserve rule (`max(NPR, DR, SR)` or the SET-gate's max(NPR, DR))
//!   ensures the held reserve is not understated. The Stochastic Exclusion Test
//!   exists precisely to decide when the SR is load-bearing; for IUL it usually
//!   is, so the SET should generally *fail* (SR retained) rather than exclude it.

use serde::{Deserialize, Serialize};

use crate::error::{ActuarialError, ActuarialResult};
use crate::interest::curve::SpotCurve;
use crate::interest::smith_wilson::{SmithWilsonConfig, fit_smith_wilson};

use super::AssetClass;
use super::dirsa::{ShockedScenarioSet, TreasuryRateShock};
use super::generator::{GeneratedMonth, GeneratedScenario};
use super::goes_verify::{
    GFF_K, GFF_M_BAR, GFF_S_MIN, GFF_S0, GOES_TREASURY, PrecomputedGoesYield, goes_floored_rate,
    goes_stationary_means,
};

/// Provenance of a resolved 16-scenario VM-20 SERT set (REQ-013 / REQ-025).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SertSetSource {
    /// Loaded from ClickHouse `projections.goes_sert_scenarios` for `as_of_date`
    /// (`YYYY-MM-DD`) within `(valuation_date - 12 months, valuation_date]`.
    Published { as_of_date: String },
    /// Generated deterministically from the valuation-date curve per Conning's
    /// Jan-2026 GOES SERT / VM-20 Appendix 1.F specification when no published
    /// set falls within the 12-month window.
    Generated,
}

/// Source of the prescribed ultimate (long-term) yield curve for Scenario 12.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum UltimateCurve {
    /// Build the ultimate curve from the observable nodes via Smith-Wilson UFR
    /// extrapolation (S1). Grades the illiquid long end toward the configured UFR.
    SmithWilson(SmithWilsonConfig),
    /// A prescribed ultimate curve supplied directly as `(tenor_months, rate)`.
    Explicit(Vec<(u32, f64)>),
}

/// Configuration for the Conning Jan-2026 GOES SERT / VM-20 Appendix 1.F
/// 16-scenario deterministic fallback generator (`REQ-025`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoesSertConfig {
    /// Observable (`TIME 0`) Treasury spot yield curve, `(tenor_months, annual_spot_rate)`.
    pub observable_curve: Vec<(u32, f64)>,
    /// Output tenor set in months. When empty, defaults to the 33 GOES spot
    /// tenors (`[1, 3, 6, 12, 24, ..., 360]`, [`goes_spot_tenors`]).
    #[serde(default)]
    pub tenors: Vec<u32>,
    /// Number of monthly steps `m = 1..=projection_months` after `TIME 0`
    /// (`months.len() == 1 + projection_months as usize`).
    #[serde(default = "default_sert_projection_months")]
    pub projection_months: u32,
    /// Flat additive credit spread stamped on every generated month.
    #[serde(default)]
    pub credit_spread: f64,
}

fn default_sert_projection_months() -> u32 {
    360
}

impl GoesSertConfig {
    /// Construct a [`GoesSertConfig`] over the canonical 33 GOES spot tenors
    /// with zero flat credit spread.
    pub fn new(observable_curve: Vec<(u32, f64)>, projection_months: u32) -> Self {
        Self {
            observable_curve,
            tenors: Vec::new(),
            projection_months,
            credit_spread: 0.0,
        }
    }
}

/// The canonical 33 NAIC GOES Treasury spot tenors in months:
/// `1m, 3m, 6m`, and `1y..=30y` (`12, 24, ..., 360`).
pub fn goes_spot_tenors() -> Vec<u32> {
    let mut t = Vec::with_capacity(33);
    t.extend([1u32, 3, 6]);
    t.extend((1..=30).map(|y| y * 12));
    t
}

/// Configuration for the prescribed VM-20 generators.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrescribedVm20Config {
    /// Observable (month-0) yield curve, `(tenor_months, annual_rate)`.
    pub observable_curve: Vec<(u32, f64)>,
    /// Source of the ultimate (long-term) curve graded toward.
    pub ultimate: UltimateCurve,
    /// Months over which each tenor grades observable → ultimate (default 120).
    pub transition_months: u32,
    /// Prescribed deterministic annual equity return (default ≈ 0.04).
    pub equity_return_annual: f64,
    /// Flat additive credit spread carried on every month.
    pub credit_spread: f64,
    /// Output tenor set for the generated yield curves (months).
    pub tenors: Vec<u32>,
    /// Projection horizon in months.
    pub projection_months: u32,
}

/// Generator for the prescribed VM-20 scenarios.
pub struct PrescribedVm20Generator;

impl PrescribedVm20Generator {
    /// Generate **Scenario 12** (the Deterministic Reserve scenario): one
    /// deterministic [`GeneratedScenario`] grading observable → ultimate over
    /// `transition_months` with a prescribed constant equity path (REQ-002/004).
    pub fn scenario_12(cfg: &PrescribedVm20Config) -> ActuarialResult<GeneratedScenario> {
        validate(cfg)?;

        let observable = SpotCurve::new(cfg.observable_curve.clone());
        let ultimate = build_ultimate(cfg)?;
        let shortest = cfg.tenors.iter().copied().min().unwrap(); // tenors non-empty (validated)
        let obs_shortest = observable.spot_rate(shortest);
        let ult_shortest = ultimate.spot_rate(shortest);
        let tenor_endpoints: Vec<(u32, f64, f64)> = cfg
            .tenors
            .iter()
            .map(|&t| (t, observable.spot_rate(t), ultimate.spot_rate(t)))
            .collect();
        let monthly_equity = cfg.equity_return_annual / 12.0;

        let months = (0..cfg.projection_months)
            .map(|m| {
                // Per-tenor linear grade: w = 0 at month 0, 1 at the transition
                // month, held at 1 afterward.
                let w = m.min(cfg.transition_months) as f64 / cfg.transition_months as f64;
                let one_minus_w = 1.0 - w;
                let yield_curve: Vec<(u32, f64)> = tenor_endpoints
                    .iter()
                    .map(|&(t, obs, ult)| (t, one_minus_w * obs + w * ult))
                    .collect();
                GeneratedMonth {
                    month: m,
                    risk_free_rate: one_minus_w * obs_shortest + w * ult_shortest,
                    credit_spread: cfg.credit_spread,
                    yield_curve,
                    equity_return: Some(monthly_equity),
                    asset_class_returns: None,
                    factor_values: [0.0; 3], // prescribed path — no CIR re-calibration
                    derived: Vec::new(),
                }
            })
            .collect();

        Ok(GeneratedScenario {
            scenario_index: 12,
            months,
        })
    }

    /// Generate the prescribed **16-member Stochastic Exclusion Test set** as a
    /// zero-clone [`ShockedScenarioSet`] view container: one owned Scenario-12
    /// baseline (member 0) plus lazy shocked views for members `1..=N`.
    ///
    /// Use this when the consumer accepts [`super::ScenarioView`] and does not
    /// need `1 + shocks.len()` owned copies of [`GeneratedScenario`].
    pub fn stochastic_exclusion_test_views(
        cfg: &PrescribedVm20Config,
        shocks: &[TreasuryRateShock],
    ) -> ActuarialResult<ShockedScenarioSet> {
        if shocks.is_empty() {
            return Err(ActuarialError::Validation(
                "prescribed_vm20: stochastic exclusion test set requires at least one shock".into(),
            ));
        }
        let baseline = Self::scenario_12(cfg)?;
        Ok(ShockedScenarioSet::new(baseline, shocks.to_vec()))
    }

    /// Generate the prescribed **16-member Stochastic Exclusion Test set**: the
    /// unshocked Scenario-12 baseline (member 0) plus one member per shock
    /// (REQ-010/012). Returns `1 + shocks.len()` deterministic scenarios,
    /// re-indexed `0..N`. Pass [`default_set_shocks`] (15 shocks) for the
    /// canonical 16-member set; register via
    /// `ScenarioRegistry::register_generated_set(set_name, set)`.
    pub fn stochastic_exclusion_test_set(
        cfg: &PrescribedVm20Config,
        shocks: &[TreasuryRateShock],
    ) -> ActuarialResult<Vec<GeneratedScenario>> {
        if shocks.is_empty() {
            return Err(ActuarialError::Validation(
                "prescribed_vm20: stochastic exclusion test set requires at least one shock".into(),
            ));
        }
        // Member 0 = unshocked baseline (moved, not cloned); members 1..=N = baseline + each shock.
        let mut baseline = Self::scenario_12(cfg)?;
        baseline.scenario_index = 0;
        let mut scenarios = Vec::with_capacity(1 + shocks.len());
        scenarios.push(baseline);
        for (i, shock) in shocks.iter().enumerate() {
            let mut s = scenarios[0].clone();
            s.scenario_index = (i + 1) as u32;
            shock.apply(std::slice::from_mut(&mut s));
            scenarios.push(s);
        }
        Ok(scenarios)
    }

    /// Generate the **16-scenario NAIC GOES SERT / VM-20 Appendix 1.F** set
    /// deterministically from the valuation-date spot curve (`REQ-025`),
    /// tagged [`SertSetSource::Generated`].
    ///
    /// Scenarios are indexed `0..16` corresponding to Scenarios `1..=16`
    /// (`ScenarioRegistry::register_generated_set(prefix, set)` names them
    /// `{prefix}_001`..`{prefix}_016`, where `_009` is the Scenario 9 zero-shock
    /// baseline and `_012` is the Scenario 12 deterministic valuation path):
    ///
    /// 1. Pop up, high equity | 2. Pop up, low equity
    /// 3. Pop down, high equity | 4. Pop down, low equity
    /// 5. Up/down, high equity | 6. Up/down, low equity
    /// 7. Down/up, high equity | 8. Down/up, low equity
    /// 9. Baseline scenario (all shocks zero)
    /// 10. Inverted yield curves
    /// 11. Volatile equity returns
    /// 12. Deterministic scenario for valuation
    /// 13. Delayed pop up, high equity | 14. Delayed pop up, low equity
    /// 15. Delayed pop down, high equity | 16. Delayed pop down, low equity
    pub fn goes_sert_16(
        cfg: &GoesSertConfig,
    ) -> ActuarialResult<(Vec<GeneratedScenario>, SertSetSource)> {
        validate_goes_sert(cfg)?;

        let tenors: Vec<u32> = if cfg.tenors.is_empty() {
            goes_spot_tenors()
        } else {
            cfg.tenors.clone()
        };
        let tenors_years: Vec<f64> = tenors.iter().map(|&m| m as f64 / 12.0).collect();

        // Sort observable (tenor_years, spot_rate) nodes for linear spot interpolation.
        let mut market_curve: Vec<(f64, f64)> = cfg
            .observable_curve
            .iter()
            .map(|&(m, r)| (m as f64 / 12.0, r))
            .collect();
        market_curve.sort_by(|a, b| a.0.total_cmp(&b.0));

        // Anchor initial factor states to the real-world stationary means X* so
        // Scenario 9 (zero shocks) stays invariant at the valuation-date curve,
        // and close the t=0 residual via the time-homogeneous CIR++ shift l(τ).
        let x0 = goes_stationary_means(&GOES_TREASURY);
        let precomputed_yields: Vec<PrecomputedGoesYield> = tenors_years
            .iter()
            .map(|&tau| PrecomputedGoesYield::new(&GOES_TREASURY, tau))
            .collect();
        let shift: Vec<f64> = tenors_years
            .iter()
            .zip(precomputed_yields.iter())
            .map(|(&tau, py)| {
                let mkt =
                    crate::interest::interpolate_linear_f64(&market_curve, tau).unwrap_or(0.0);
                let shadow_0 = invert_goes_floored_rate(mkt);
                shadow_0 - py.eval(&x0)
            })
            .collect();

        let shortest_idx = tenors
            .iter()
            .enumerate()
            .min_by_key(|&(_, &t)| t)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let fi_tenor_idx = closest_tenor_index(&tenors, 180);
        let hy_tenor_idx = closest_tenor_index(&tenors, 84);

        let initial_curve: Vec<(u32, f64)> = tenors
            .iter()
            .enumerate()
            .map(|(ti, &tm)| {
                let shadow = precomputed_yields[ti].eval(&x0) + shift[ti];
                let floored = goes_floored_rate(shadow, GFF_K, GFF_M_BAR, GFF_S0, GFF_S_MIN);
                (tm, floored)
            })
            .collect();

        let zero_asset_returns = vec![
            (AssetClass::Equity, 0.0),
            (AssetClass::InternationalEquity, 0.0),
            (AssetClass::MoneyMarket, 0.0),
            (AssetClass::FixedIncome, 0.0),
            (AssetClass::Alternatives, 0.0),
        ];

        const DT_WEEKLY: f64 = 1.0 / 48.0;
        let mut scenarios = Vec::with_capacity(16);

        for scen_num in 1u32..=16 {
            let mut months = Vec::with_capacity(cfg.projection_months as usize + 1);
            months.push(GeneratedMonth {
                month: 0,
                risk_free_rate: initial_curve[shortest_idx].1,
                credit_spread: cfg.credit_spread,
                yield_curve: initial_curve.clone(),
                equity_return: Some(0.0),
                asset_class_returns: Some(zero_asset_returns.clone()),
                factor_values: x0,
                derived: Vec::new(),
            });

            let mut x = x0;
            let mut prev_fi_ust = initial_curve[fi_tenor_idx].1;
            let mut prev_hy_ust = initial_curve[hy_tenor_idx].1;

            for m in 1..=cfg.projection_months {
                let (w2, w3) = sert_weekly_treasury_shocks(scen_num, m);
                let z = [0.0, w2, w3];
                for _ in 0..4 {
                    super::goes_verify::step_goes_real_world(&mut x, &GOES_TREASURY, DT_WEEKLY, &z);
                }

                let yield_curve: Vec<(u32, f64)> = tenors
                    .iter()
                    .enumerate()
                    .map(|(ti, &tm)| {
                        let shadow = precomputed_yields[ti].eval(&x) + shift[ti];
                        let floored =
                            goes_floored_rate(shadow, GFF_K, GFF_M_BAR, GFF_S0, GFF_S_MIN);
                        (tm, floored)
                    })
                    .collect();

                let ust_1m = yield_curve[shortest_idx].1;
                let curr_fi_ust = yield_curve[fi_tenor_idx].1;
                let curr_hy_ust = yield_curve[hy_tenor_idx].1;

                let (eq_total, asset_returns) = sert_monthly_asset_returns(
                    scen_num,
                    m,
                    ust_1m,
                    prev_fi_ust,
                    curr_fi_ust,
                    prev_hy_ust,
                    curr_hy_ust,
                );

                prev_fi_ust = curr_fi_ust;
                prev_hy_ust = curr_hy_ust;

                months.push(GeneratedMonth {
                    month: m,
                    risk_free_rate: ust_1m,
                    credit_spread: cfg.credit_spread,
                    yield_curve,
                    equity_return: Some(eq_total),
                    asset_class_returns: Some(asset_returns),
                    factor_values: x,
                    derived: Vec::new(),
                });
            }

            scenarios.push(GeneratedScenario {
                scenario_index: scen_num - 1,
                months,
            });
        }

        Ok((scenarios, SertSetSource::Generated))
    }
}

// ── Conning Jan-2026 GOES SERT / VM-20 Appendix 1.F helpers ───────────

/// Cumulative 90th-percentile standard normal quantile `Φ⁻¹(0.90)`.
const SERT_Z_90: f64 = 1.2815515655446004;
/// GOES State #2 / State #3 shock ratio `√2 − 1` on non-Scenario-10 paths.
const SERT_S2_RATIO: f64 = std::f64::consts::SQRT_2 - 1.0;

fn validate_goes_sert(cfg: &GoesSertConfig) -> ActuarialResult<()> {
    if cfg.observable_curve.is_empty() {
        return Err(ActuarialError::Validation(
            "goes_sert_16: observable_curve must not be empty".into(),
        ));
    }
    if cfg.projection_months == 0 {
        return Err(ActuarialError::Validation(
            "goes_sert_16: projection_months must be > 0".into(),
        ));
    }
    if !cfg.credit_spread.is_finite() {
        return Err(ActuarialError::Validation(
            "goes_sert_16: credit_spread must be finite".into(),
        ));
    }
    if cfg
        .observable_curve
        .iter()
        .any(|&(t, r)| t == 0 || !r.is_finite())
    {
        return Err(ActuarialError::Validation(
            "goes_sert_16: observable_curve tenors must be > 0 and rates finite".into(),
        ));
    }
    if cfg.tenors.contains(&0) {
        return Err(ActuarialError::Validation(
            "goes_sert_16: tenors must be > 0".into(),
        ));
    }
    Ok(())
}

/// Invert [`goes_floored_rate`] on `[GFF_S0, GFF_K)` so an already-floored low
/// market spot rate (`0.0 <= market < GFF_K`) maps to the shadow rate `s` whose
/// floored value reproduces `market` at `TIME 0`. Above `GFF_K`, `s = market`
/// identically.
fn invert_goes_floored_rate(market: f64) -> f64 {
    if market >= GFF_K || market <= 0.0 {
        return market;
    }
    let mut lo = GFF_S0;
    let mut hi = GFF_K;
    for _ in 0..56 {
        let mid = 0.5 * (lo + hi);
        if goes_floored_rate(mid, GFF_K, GFF_M_BAR, GFF_S0, GFF_S_MIN) < market {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

fn closest_tenor_index(tenors: &[u32], target_months: u32) -> usize {
    let target = target_months as i64;
    tenors
        .iter()
        .enumerate()
        .min_by_key(|&(_, &t)| (t as i64 - target).abs())
        .map(|(i, _)| i)
        .unwrap_or(0)
}

/// Monthly AIRG quantile shock `a_m = z_90 · (√m − √(m − 1))` (`m >= 1`).
#[inline]
fn airg_quantile_shock(m: u32) -> f64 {
    SERT_Z_90 * ((m as f64).sqrt() - ((m - 1) as f64).sqrt())
}

/// Weekly `(w2_m, w3_m)` Treasury factor shocks (`w1_m = 0`) for SERT scenario
/// `scen_num` (`1..=16`) in month `m` (`1..=projection_months`), per Conning's
/// Jan-2026 GOES SERT documentation & VM-20 Appendix 1.F (cross-checked against
/// published `2026-03-31` SERT checkpoints through month 600):
///
/// - `#1, #2` (Pop up) / `#3, #4` (Pop down): `w3 = ±0.5 · a_m`, `w2 = (√2 − 1) · w3`.
/// - `#5, #6` (Up/down) / `#7, #8` (Down/up): periodic 120-month cycle (60m `+`,
///   60m `-` for `#5/#6`; exact opposite `-`/`+` for `#7/#8`) with `|w3| = 0.0827`,
///   `w2 = (√2 − 1) · w3` (`±0.0343`).
/// - `#9` (Baseline) & `#11` (Volatile equity): `w2 = w3 = 0`.
/// - `#10` (Inverted yield curves): periodic 72-month cycle (36m `+`, 36m `-`)
///   with `w2 = ±0.1884`, `w3 = ∓0.0628` (`-1/3` slope shock).
/// - `#12` (Deterministic valuation): `w2 = -0.0113, w3 = -0.0273` in months
///   `1..=240` (first 20 years) and `+50 bps`-shifted `w2 = +0.0021, w3 = +0.0050`
///   in months `241+`.
/// - `#13, #14` (Delayed pop up) / `#15, #16` (Delayed pop down): zero Treasury
///   shock in months `1..=120` (first 10 years), `±0.5 · √2 · z_90 · (√(m−120) − √(m−121))`
///   catch-up shock in months `121..=240`, and `±0.5 · a_m` in months `241+`.
fn sert_weekly_treasury_shocks(scen_num: u32, m: u32) -> (f64, f64) {
    match scen_num {
        1 | 2 => {
            let w3 = 0.5 * airg_quantile_shock(m);
            (SERT_S2_RATIO * w3, w3)
        }
        3 | 4 => {
            let w3 = -0.5 * airg_quantile_shock(m);
            (SERT_S2_RATIO * w3, w3)
        }
        5 | 6 => {
            let sign = if ((m - 1) % 120) < 60 { 1.0 } else { -1.0 };
            let w3 = sign * 0.0827;
            (SERT_S2_RATIO * w3, w3)
        }
        7 | 8 => {
            let sign = if ((m - 1) % 120) < 60 { -1.0 } else { 1.0 };
            let w3 = sign * 0.0827;
            (SERT_S2_RATIO * w3, w3)
        }
        9 | 11 => (0.0, 0.0),
        10 => {
            let sign = if ((m - 1) % 72) < 36 { 1.0 } else { -1.0 };
            (sign * 0.1884, -sign * 0.0628)
        }
        12 => {
            if m <= 240 {
                (-0.0113, -0.0273)
            } else {
                (0.0021, 0.0050)
            }
        }
        13 | 14 => {
            let w3 = if m <= 120 {
                0.0
            } else if m <= 240 {
                0.5 * std::f64::consts::SQRT_2 * airg_quantile_shock(m - 120)
            } else {
                0.5 * airg_quantile_shock(m)
            };
            (SERT_S2_RATIO * w3, w3)
        }
        15 | 16 => {
            let w3 = if m <= 120 {
                0.0
            } else if m <= 240 {
                -0.5 * std::f64::consts::SQRT_2 * airg_quantile_shock(m - 120)
            } else {
                -0.5 * airg_quantile_shock(m)
            };
            (SERT_S2_RATIO * w3, w3)
        }
        _ => unreachable!("SERT scenario number must be in 1..=16"),
    }
}

/// Deterministic monthly `(large_cap_total_return, asset_class_returns)` for
/// SERT scenario `scen_num` (`1..=16`) in month `m` (`1..=projection_months`).
///
/// Scenarios 13–16 are **un-delayed** on equity per Conning's SERT documentation
/// (`#13, #15` match `#1` identically; `#14, #16` match `#2` identically).
fn sert_monthly_asset_returns(
    scen_num: u32,
    m: u32,
    ust_1m_spot: f64,
    prev_fi_ust: f64,
    curr_fi_ust: f64,
    prev_hy_ust: f64,
    curr_hy_ust: f64,
) -> (f64, Vec<(AssetClass, f64)>) {
    // Moment-matched GEMS SVJ Large Cap annualized price drift & vol.
    const MU_LARGE_CAP_PRICE: f64 = 0.0875;
    const SIGMA_LARGE_CAP: f64 = 0.145;
    const IG_SPREAD: f64 = 0.0115;
    const IG_DURATION: f64 = 11.5;
    const HY_SPREAD: f64 = 0.0320;
    const HY_DURATION: f64 = 4.5;

    let z_eq = match scen_num {
        // High equity (including un-delayed Delayed Pop scenarios #13, #15).
        1 | 3 | 5 | 7 | 13 | 15 => airg_quantile_shock(m),
        // Low equity (including un-delayed Delayed Pop scenarios #14, #16).
        2 | 4 | 6 | 8 | 14 | 16 => -airg_quantile_shock(m),
        // Baseline & Inverted curve: zero equity shock.
        9 | 10 => 0.0,
        // Volatile equity: alternating 10-year (120-month) down / up volatility cycle.
        11 => {
            if ((m - 1) % 240) < 120 {
                -0.30
            } else {
                0.30
            }
        }
        // Scenario 12 deterministic valuation: -0.0645 monthly shock.
        12 => -0.0645,
        _ => unreachable!("SERT scenario number must be in 1..=16"),
    };

    let dt = 1.0 / 12.0;
    let large_cap_price = crate::common::det_math::exp(
        (MU_LARGE_CAP_PRICE - 0.5 * SIGMA_LARGE_CAP * SIGMA_LARGE_CAP) * dt
            + SIGMA_LARGE_CAP * dt.sqrt() * z_eq,
    ) - 1.0;
    let large_cap_div = 0.001018 + 0.000635 * large_cap_price;
    let large_cap_total = large_cap_price + large_cap_div;

    // Conning's exact linear International Diversified Equity price relation
    // `0.864 * large_cap_price + 0.0063 / 12.0` plus dividend yield.
    let intl_price = 0.864 * large_cap_price + 0.0063 / 12.0;
    let intl_div = 0.001481 + 0.001211 * intl_price;
    let intl_total = intl_price + intl_div;

    let money_market_total = ust_1m_spot / 12.0;

    let fi_income = (prev_fi_ust + IG_SPREAD) * dt;
    let fi_price = -IG_DURATION * (curr_fi_ust - prev_fi_ust);
    let fixed_income_total = fi_income + fi_price;

    let hy_income = (prev_hy_ust + HY_SPREAD) * dt;
    let hy_price = -HY_DURATION * (curr_hy_ust - prev_hy_ust) + 0.20 * large_cap_price;
    let alternatives_total = hy_income + hy_price;

    let classes = vec![
        (AssetClass::Equity, large_cap_total),
        (AssetClass::InternationalEquity, intl_total),
        (AssetClass::MoneyMarket, money_market_total),
        (AssetClass::FixedIncome, fixed_income_total),
        (AssetClass::Alternatives, alternatives_total),
    ];

    (large_cap_total, classes)
}

/// The default **illustrative** 15-shock set for the Stochastic Exclusion Test,
/// spanning parallel / slope / curvature / key-rate movements (aligned to S2's
/// explicit parallel/slope/curvature factor dimensions). Combined with the
/// unshocked baseline this yields the canonical 16-member set. These are **not**
/// the verbatim NAIC Valuation Manual shocks (REQ-011/042).
pub fn default_set_shocks(tenors: &[u32]) -> Vec<TreasuryRateShock> {
    let short = tenors.iter().copied().min().unwrap_or(0);
    let long = tenors.iter().copied().max().unwrap_or(0);
    let belly = tenors.get(tenors.len() / 2).copied().unwrap_or(short);
    vec![
        TreasuryRateShock::parallel("parallel +50bp", 50.0, tenors),
        TreasuryRateShock::parallel("parallel -50bp", -50.0, tenors),
        TreasuryRateShock::parallel("parallel +100bp", 100.0, tenors),
        TreasuryRateShock::parallel("parallel -100bp", -100.0, tenors),
        TreasuryRateShock::parallel("parallel +200bp", 200.0, tenors),
        TreasuryRateShock::parallel("parallel -200bp", -200.0, tenors),
        graded_shock("steepener 50bp", tenors, -50.0, 50.0),
        graded_shock("flattener 50bp", tenors, 50.0, -50.0),
        butterfly_shock("butterfly up 50bp", tenors, 50.0, -50.0),
        butterfly_shock("butterfly down 50bp", tenors, -50.0, 50.0),
        TreasuryRateShock::key_rate(format!("KRD {short}mo +50bp"), short, 50.0),
        TreasuryRateShock::key_rate(format!("KRD {belly}mo +50bp"), belly, 50.0),
        TreasuryRateShock::key_rate(format!("KRD {long}mo +50bp"), long, 50.0),
        TreasuryRateShock::key_rate(format!("KRD {long}mo -50bp"), long, -50.0),
        TreasuryRateShock::key_rate(format!("KRD {belly}mo -50bp"), belly, -50.0),
    ]
}

/// A shock whose per-tenor shift grades linearly from `short_bp` (shortest
/// tenor) to `long_bp` (longest) across `tenors`. Steepener = `(-, +)`,
/// flattener = `(+, -)` — the deterministic analogue of S2's slope factor.
fn graded_shock(label: &str, tenors: &[u32], short_bp: f64, long_bp: f64) -> TreasuryRateShock {
    let n = tenors.len();
    let shifts = tenors
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            let frac = if n > 1 {
                i as f64 / (n - 1) as f64
            } else {
                0.0
            };
            let bp = short_bp + frac * (long_bp - short_bp);
            (t, bp / 10_000.0)
        })
        .collect();
    TreasuryRateShock {
        label: label.to_string(),
        shifts,
    }
}

/// A butterfly shock: wings (ends) shifted `wing_bp`, belly (middle) `belly_bp`,
/// graded by distance from the middle tenor — the analogue of S2's curvature
/// factor.
fn butterfly_shock(label: &str, tenors: &[u32], wing_bp: f64, belly_bp: f64) -> TreasuryRateShock {
    let n = tenors.len();
    let mid = (n.saturating_sub(1)) as f64 / 2.0;
    let shifts = tenors
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            let d = if mid > 0.0 {
                (i as f64 - mid).abs() / mid
            } else {
                0.0
            };
            let bp = belly_bp + d * (wing_bp - belly_bp);
            (t, bp / 10_000.0)
        })
        .collect();
    TreasuryRateShock {
        label: label.to_string(),
        shifts,
    }
}

/// Build the ultimate `SpotCurve` from the configured source.
fn build_ultimate(cfg: &PrescribedVm20Config) -> ActuarialResult<SpotCurve> {
    match &cfg.ultimate {
        UltimateCurve::SmithWilson(sw) => {
            Ok(fit_smith_wilson(&cfg.observable_curve, sw)?.into_spot_curve())
        }
        UltimateCurve::Explicit(nodes) => {
            if nodes.is_empty() {
                return Err(ActuarialError::Validation(
                    "prescribed_vm20: explicit ultimate curve must have at least one node".into(),
                ));
            }
            for &(tenor, rate) in nodes {
                if tenor == 0 {
                    return Err(ActuarialError::Validation(
                        "prescribed_vm20: explicit ultimate curve tenors must be > 0".into(),
                    ));
                }
                if !rate.is_finite() || rate <= -1.0 {
                    return Err(ActuarialError::Validation(format!(
                        "prescribed_vm20: explicit ultimate curve rate at {tenor}m must be finite and > -1.0, got {rate}"
                    )));
                }
            }
            Ok(SpotCurve::new(nodes.clone()))
        }
    }
}

/// Validate the shared config (REQ-040).
fn validate(cfg: &PrescribedVm20Config) -> ActuarialResult<()> {
    if cfg.observable_curve.is_empty() {
        return Err(ActuarialError::Validation(
            "prescribed_vm20: observable_curve must not be empty".into(),
        ));
    }
    if cfg.tenors.is_empty() {
        return Err(ActuarialError::Validation(
            "prescribed_vm20: tenors must not be empty".into(),
        ));
    }
    if cfg.transition_months == 0 {
        return Err(ActuarialError::Validation(
            "prescribed_vm20: transition_months must be > 0".into(),
        ));
    }
    if cfg.projection_months == 0 {
        return Err(ActuarialError::Validation(
            "prescribed_vm20: projection_months must be > 0".into(),
        ));
    }
    if !cfg.equity_return_annual.is_finite()
        || cfg.equity_return_annual <= -1.0
        || !cfg.credit_spread.is_finite()
    {
        return Err(ActuarialError::Validation(
            "prescribed_vm20: equity_return_annual must be finite and > -1.0, and credit_spread must be finite".into(),
        ));
    }
    if cfg.tenors.contains(&0) {
        return Err(ActuarialError::Validation(
            "prescribed_vm20: tenors must be > 0".into(),
        ));
    }
    if cfg
        .observable_curve
        .iter()
        .any(|&(t, r)| t == 0 || !r.is_finite() || r <= -1.0)
    {
        return Err(ActuarialError::Validation(
            "prescribed_vm20: observable_curve tenors must be > 0 and rates must be finite and > -1.0"
                .into(),
        ));
    }
    Ok(())
}

/// Load a [`PrescribedVm20Config`] from a TOML file (esg-vm20-prescribed S3 /
/// engine-scenario-registry). The loader lives here (rather than in the engine
/// binary) because `actuarial-math` carries the `toml` dependency.
pub fn load_config(path: &std::path::Path) -> ActuarialResult<PrescribedVm20Config> {
    let content = std::fs::read_to_string(path)?;
    parse_config(&content, &format!("{path:?}"))
}

/// Parse a [`PrescribedVm20Config`] from a TOML string.
pub fn parse_config(content: &str, label: &str) -> ActuarialResult<PrescribedVm20Config> {
    toml::from_str(content)
        .map_err(|e| ActuarialError::Validation(format!("prescribed VM-20 config {label}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observable() -> Vec<(u32, f64)> {
        vec![
            (3, 0.02),
            (12, 0.024),
            (60, 0.030),
            (120, 0.034),
            (240, 0.036),
        ]
    }

    fn explicit_cfg() -> PrescribedVm20Config {
        PrescribedVm20Config {
            observable_curve: observable(),
            // A higher, flatter prescribed ultimate curve.
            ultimate: UltimateCurve::Explicit(vec![
                (3, 0.040),
                (12, 0.042),
                (60, 0.045),
                (120, 0.047),
                (240, 0.048),
            ]),
            transition_months: 120,
            equity_return_annual: 0.04,
            credit_spread: 0.01,
            tenors: vec![3, 12, 60, 120, 240],
            projection_months: 360,
        }
    }

    fn rate_at(scn: &GeneratedScenario, month: usize, tenor: u32) -> f64 {
        scn.months[month]
            .yield_curve
            .iter()
            .find(|(t, _)| *t == tenor)
            .unwrap()
            .1
    }

    // ---- T-002: grade behavior ----

    #[test]
    fn scenario_12_month0_is_observable() {
        let s = PrescribedVm20Generator::scenario_12(&explicit_cfg()).unwrap();
        for &(t, r) in &observable() {
            assert!((rate_at(&s, 0, t) - r).abs() < 1e-9, "tenor {t}");
        }
    }

    #[test]
    fn scenario_12_reaches_and_holds_ultimate() {
        let cfg = explicit_cfg();
        let s = PrescribedVm20Generator::scenario_12(&cfg).unwrap();
        let ultimate = [(3, 0.040), (60, 0.045), (240, 0.048)];
        // At the transition month, each tenor equals the ultimate.
        for &(t, u) in &ultimate {
            assert!(
                (rate_at(&s, cfg.transition_months as usize, t) - u).abs() < 1e-9,
                "tenor {t} at transition"
            );
            // Held afterward.
            assert!(
                (rate_at(&s, cfg.transition_months as usize + 60, t) - u).abs() < 1e-9,
                "tenor {t} held after transition"
            );
        }
    }

    #[test]
    fn scenario_12_midpoint_is_linear() {
        let cfg = explicit_cfg();
        let s = PrescribedVm20Generator::scenario_12(&cfg).unwrap();
        let mid = (cfg.transition_months / 2) as usize; // w = 0.5
        // tenor 60: observable 0.030, ultimate 0.045 → midpoint 0.0375.
        assert!(
            (rate_at(&s, mid, 60) - 0.0375).abs() < 1e-9,
            "got {}",
            rate_at(&s, mid, 60)
        );
    }

    // ---- T-002: equity + determinism ----

    #[test]
    fn scenario_12_equity_is_prescribed_constant() {
        let s = PrescribedVm20Generator::scenario_12(&explicit_cfg()).unwrap();
        for m in &s.months {
            assert_eq!(m.equity_return, Some(0.04 / 12.0));
            assert_eq!(m.credit_spread, 0.01);
            assert_eq!(m.factor_values, [0.0; 3]);
        }
        assert_eq!(s.months.len(), 360);
        assert_eq!(s.scenario_index, 12);
    }

    #[test]
    fn scenario_12_is_deterministic() {
        let a = PrescribedVm20Generator::scenario_12(&explicit_cfg()).unwrap();
        let b = PrescribedVm20Generator::scenario_12(&explicit_cfg()).unwrap();
        for (m1, m2) in a.months.iter().zip(&b.months) {
            assert_eq!(m1.yield_curve, m2.yield_curve);
            assert_eq!(m1.risk_free_rate, m2.risk_free_rate);
        }
    }

    // ---- T-003: Smith-Wilson ultimate ----

    #[test]
    fn scenario_12_smith_wilson_ultimate_matches_s1_curve() {
        let sw = SmithWilsonConfig {
            ufr: 0.045,
            last_liquid_point_months: 240,
            convergence_period_months: 480,
            alpha: Some(0.1),
        };
        let mut cfg = explicit_cfg();
        cfg.ultimate = UltimateCurve::SmithWilson(sw.clone());
        let s = PrescribedVm20Generator::scenario_12(&cfg).unwrap();
        // At/after transition, the curve equals the S1 Smith-Wilson curve.
        let s1 = fit_smith_wilson(&observable(), &sw)
            .expect("fit")
            .into_spot_curve();
        for &t in &cfg.tenors {
            assert!(
                (rate_at(&s, cfg.transition_months as usize, t) - s1.spot_rate(t)).abs() < 1e-9,
                "tenor {t}"
            );
        }
    }

    // ---- T-001: validation ----

    #[test]
    fn scenario_12_validation() {
        let mut cfg = explicit_cfg();
        cfg.transition_months = 0;
        assert!(PrescribedVm20Generator::scenario_12(&cfg).is_err());
        let mut cfg = explicit_cfg();
        cfg.tenors.clear();
        assert!(PrescribedVm20Generator::scenario_12(&cfg).is_err());
        let mut cfg = explicit_cfg();
        cfg.observable_curve.clear();
        assert!(PrescribedVm20Generator::scenario_12(&cfg).is_err());
        let mut cfg = explicit_cfg();
        cfg.ultimate = UltimateCurve::Explicit(vec![]);
        assert!(PrescribedVm20Generator::scenario_12(&cfg).is_err());
    }

    // ---- PR-2: 16 Stochastic Exclusion Test scenarios ----

    #[test]
    fn set_has_16_members_baseline_plus_15() {
        let cfg = explicit_cfg();
        let shocks = default_set_shocks(&cfg.tenors);
        assert_eq!(shocks.len(), 15);
        let set = PrescribedVm20Generator::stochastic_exclusion_test_set(&cfg, &shocks).unwrap();
        assert_eq!(set.len(), 16);
        for (i, s) in set.iter().enumerate() {
            assert_eq!(s.scenario_index, i as u32);
        }
        // Member 0 is the unshocked Scenario-12 baseline.
        let baseline = PrescribedVm20Generator::scenario_12(&cfg).unwrap();
        assert_eq!(set[0].months[0].yield_curve, baseline.months[0].yield_curve);
    }

    #[test]
    fn set_parallel_up_raises_all_tenors() {
        let cfg = explicit_cfg();
        let shocks = vec![TreasuryRateShock::parallel("p", 100.0, &cfg.tenors)];
        let set = PrescribedVm20Generator::stochastic_exclusion_test_set(&cfg, &shocks).unwrap();
        for (b, s) in set[0].months[0]
            .yield_curve
            .iter()
            .zip(&set[1].months[0].yield_curve)
        {
            assert!(
                (s.1 - b.1 - 0.01).abs() < 1e-12,
                "tenor {}: not +100bp",
                b.0
            );
        }
    }

    #[test]
    fn set_steepener_drops_short_raises_long() {
        let cfg = explicit_cfg();
        let shocks = vec![graded_shock("steep", &cfg.tenors, -50.0, 50.0)];
        let set = PrescribedVm20Generator::stochastic_exclusion_test_set(&cfg, &shocks).unwrap();
        let b = &set[0].months[0].yield_curve;
        let s = &set[1].months[0].yield_curve;
        let short_change = s[0].1 - b[0].1;
        let long_change = s[s.len() - 1].1 - b[b.len() - 1].1;
        assert!(short_change < 0.0, "short should drop: {short_change}");
        assert!(long_change > 0.0, "long should rise: {long_change}");
    }

    #[test]
    fn set_is_deterministic() {
        let cfg = explicit_cfg();
        let shocks = default_set_shocks(&cfg.tenors);
        let a = PrescribedVm20Generator::stochastic_exclusion_test_set(&cfg, &shocks).unwrap();
        let b = PrescribedVm20Generator::stochastic_exclusion_test_set(&cfg, &shocks).unwrap();
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.months[0].yield_curve, y.months[0].yield_curve);
        }
    }

    #[test]
    fn set_requires_nonempty_shocks() {
        assert!(
            PrescribedVm20Generator::stochastic_exclusion_test_set(&explicit_cfg(), &[]).is_err()
        );
        assert!(
            PrescribedVm20Generator::stochastic_exclusion_test_views(&explicit_cfg(), &[]).is_err()
        );
    }

    #[test]
    fn set_views_match_owned_set_bit_for_bit() {
        let cfg = explicit_cfg();
        let shocks = default_set_shocks(&cfg.tenors);
        let owned = PrescribedVm20Generator::stochastic_exclusion_test_set(&cfg, &shocks).unwrap();
        let views =
            PrescribedVm20Generator::stochastic_exclusion_test_views(&cfg, &shocks).unwrap();

        assert_eq!(views.len(), 16);
        assert_eq!(views.len(), owned.len());

        for (i, (view, expected)) in views.iter().zip(&owned).enumerate() {
            assert_eq!(view.scenario_index(), i as u32);
            assert_eq!(view.scenario_index(), expected.scenario_index);
            assert_eq!(view.len(), expected.months.len());
            for (vm, em) in view.months().zip(&expected.months) {
                assert_eq!(vm.month(), em.month);
                assert_eq!(vm.risk_free_rate().to_bits(), em.risk_free_rate.to_bits());
                assert_eq!(vm.credit_spread().to_bits(), em.credit_spread.to_bits());
                assert_eq!(vm.equity_return(), em.equity_return);
                let vc: Vec<(u32, f64)> = vm.yield_curve_iter().collect();
                assert_eq!(vc.len(), em.yield_curve.len());
                for (&(vt, vr), &(et, er)) in vc.iter().zip(&em.yield_curve) {
                    assert_eq!(vt, et);
                    assert_eq!(vr.to_bits(), er.to_bits());
                }
            }
        }
    }

    // ---- PR-3c: serde-loadable config ----

    #[test]
    fn config_serde_roundtrips() {
        let c = explicit_cfg();
        let back: PrescribedVm20Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(c, back);
        // The Smith-Wilson ultimate variant round-trips too (adjacently-tagged).
        let mut sw = explicit_cfg();
        sw.ultimate = UltimateCurve::SmithWilson(SmithWilsonConfig {
            ufr: 0.045,
            last_liquid_point_months: 240,
            convergence_period_months: 480,
            alpha: Some(0.1),
        });
        let back2: PrescribedVm20Config = toml::from_str(&toml::to_string(&sw).unwrap()).unwrap();
        assert_eq!(sw, back2);
    }

    #[test]
    fn sample_data_file_parses_and_generates() {
        const PRESCRIBED_VM20_TOML: &str = r#"
observable_curve = [
    [1, 0.028],
    [3, 0.029],
    [6, 0.0295],
    [12, 0.030],
    [24, 0.031],
    [36, 0.032],
    [60, 0.033],
    [84, 0.034],
    [120, 0.035],
    [240, 0.038],
    [360, 0.040],
]
transition_months = 120
equity_return_annual = 0.04
credit_spread = 0.0
tenors = [1, 3, 6, 12, 24, 36, 60, 84, 120, 240, 360]
projection_months = 360

[ultimate]
kind = "explicit"
value = [
    [1, 0.037],
    [3, 0.038],
    [6, 0.039],
    [12, 0.040],
    [24, 0.041],
    [36, 0.042],
    [60, 0.043],
    [84, 0.044],
    [120, 0.045],
    [240, 0.047],
    [360, 0.048],
]
"#;
        let cfg: PrescribedVm20Config = toml::from_str(PRESCRIBED_VM20_TOML).unwrap();
        assert!(PrescribedVm20Generator::scenario_12(&cfg).is_ok());
    }

    // ---- Conning Jan-2026 GOES SERT / VM-20 Appendix 1.F 16-scenario generator ----

    fn synthetic_sert_curve() -> Vec<(u32, f64)> {
        vec![
            (1, 0.0365),
            (3, 0.0366),
            (6, 0.0368),
            (12, 0.0370),
            (24, 0.0380),
            (60, 0.0400),
            (84, 0.0415),
            (120, 0.0435),
            (240, 0.0500),
            (360, 0.0495),
        ]
    }

    fn class_return(month: &GeneratedMonth, class: AssetClass) -> f64 {
        month
            .asset_class_returns
            .as_ref()
            .expect("asset_class_returns populated")
            .iter()
            .find(|(c, _)| *c == class)
            .expect("asset class present")
            .1
    }

    #[test]
    fn goes_sert_16_validation() {
        let mut cfg = GoesSertConfig::new(synthetic_sert_curve(), 360);
        cfg.observable_curve.clear();
        assert!(PrescribedVm20Generator::goes_sert_16(&cfg).is_err());

        let mut cfg = GoesSertConfig::new(synthetic_sert_curve(), 0);
        assert!(PrescribedVm20Generator::goes_sert_16(&cfg).is_err());
        cfg.projection_months = 12;
        cfg.credit_spread = f64::NAN;
        assert!(PrescribedVm20Generator::goes_sert_16(&cfg).is_err());

        let mut cfg = GoesSertConfig::new(vec![(0, 0.03)], 12);
        assert!(PrescribedVm20Generator::goes_sert_16(&cfg).is_err());
        cfg.observable_curve = vec![(12, f64::INFINITY)];
        assert!(PrescribedVm20Generator::goes_sert_16(&cfg).is_err());

        let mut cfg = GoesSertConfig::new(synthetic_sert_curve(), 12);
        cfg.tenors = vec![12, 0, 120];
        assert!(PrescribedVm20Generator::goes_sert_16(&cfg).is_err());
    }

    #[test]
    fn goes_sert_16_time0_reproduction_and_determinism() {
        let curve = synthetic_sert_curve();
        let mut cfg = GoesSertConfig::new(curve.clone(), 60);
        cfg.credit_spread = 0.0025;

        let (set_a, src_a) = PrescribedVm20Generator::goes_sert_16(&cfg).unwrap();
        let (set_b, src_b) = PrescribedVm20Generator::goes_sert_16(&cfg).unwrap();
        assert_eq!(src_a, SertSetSource::Generated);
        assert_eq!(src_b, SertSetSource::Generated);
        assert_eq!(set_a.len(), 16);

        for (idx, (sa, sb)) in set_a.iter().zip(&set_b).enumerate() {
            assert_eq!(sa.scenario_index, idx as u32);
            assert_eq!(sa.months.len(), 61, "TIME 0..=60");
            assert_eq!(sa.months[0].yield_curve.len(), 33, "33 GOES spot tenors");

            // Exact TIME 0 reproduction at every input node.
            for &(tenor, obs) in &curve {
                let actual = rate_at(sa, 0, tenor);
                assert!(
                    (actual - obs).abs() < 1e-12,
                    "scen {} TIME 0 tenor {}m: got {}, expected {}",
                    idx + 1,
                    tenor,
                    actual,
                    obs
                );
            }
            assert!((sa.months[0].risk_free_rate - curve[0].1).abs() < 1e-12);
            assert_eq!(sa.months[0].equity_return, Some(0.0));

            // Same-host deterministic equivalence across all months (no OS-specific bit hashes).
            for (ma, mb) in sa.months.iter().zip(&sb.months) {
                assert_eq!(ma.month, mb.month);
                assert_eq!(ma.risk_free_rate, mb.risk_free_rate);
                assert_eq!(ma.credit_spread, 0.0025);
                assert_eq!(ma.yield_curve, mb.yield_curve);
                assert_eq!(ma.equity_return, mb.equity_return);
                assert_eq!(ma.asset_class_returns, mb.asset_class_returns);
            }
        }

        // Low-rate (< GFF_K = 40 bps) observable nodes are also reproduced at TIME 0.
        let low_curve = vec![(1, 0.0015), (12, 0.0025), (120, 0.0150), (360, 0.0250)];
        let (low_set, _) =
            PrescribedVm20Generator::goes_sert_16(&GoesSertConfig::new(low_curve.clone(), 12))
                .unwrap();
        for &(tenor, obs) in &low_curve {
            assert!(
                (rate_at(&low_set[0], 0, tenor) - obs).abs() < 1e-12,
                "sub-40bp TIME 0 tenor {tenor}m"
            );
        }
    }

    #[test]
    fn goes_sert_16_scenario_9_baseline_invariance_and_11_volatile_equity() {
        let cfg = GoesSertConfig::new(synthetic_sert_curve(), 360);
        let (set, _) = PrescribedVm20Generator::goes_sert_16(&cfg).unwrap();
        let scen9 = &set[8]; // Scenario 9 (0-based index 8)
        let scen11 = &set[10]; // Scenario 11 (0-based index 10)
        let t0_curve = &scen9.months[0].yield_curve;

        for m in 1..=360 {
            for ((t0, r0), (tm, rm)) in t0_curve.iter().zip(&scen9.months[m].yield_curve) {
                assert_eq!(t0, tm);
                assert!(
                    (rm - r0).abs() < 1e-12,
                    "Scenario 9 month {m} tenor {t0}m drifted: {rm} vs {r0}"
                );
            }
            // Scenario 11 has zero Treasury shocks too, so its yield curve matches Scenario 9.
            for ((_, r9), (_, r11)) in scen9.months[m]
                .yield_curve
                .iter()
                .zip(&scen11.months[m].yield_curve)
            {
                assert!((r9 - r11).abs() < 1e-12, "Scenario 11 Treasury month {m}");
            }
        }

        // Scenario 11 alternates equity volatility phases across 120-month blocks.
        let eq9_m60 = scen9.months[60].equity_return.unwrap();
        let eq11_m60 = scen11.months[60].equity_return.unwrap();
        let eq11_m180 = scen11.months[180].equity_return.unwrap();
        assert!(eq11_m60 < eq9_m60, "Scenario 11 down-phase < baseline");
        assert!(eq11_m180 > eq9_m60, "Scenario 11 up-phase > baseline");
    }

    #[test]
    fn goes_sert_16_shock_symmetries_inversion_and_delayed_pop() {
        let cfg = GoesSertConfig::new(synthetic_sert_curve(), 360);
        let (set, _) = PrescribedVm20Generator::goes_sert_16(&cfg).unwrap();

        let s1 = &set[0]; // 1: Pop up, high eq
        let s2 = &set[1]; // 2: Pop up, low eq
        let s3 = &set[2]; // 3: Pop down, high eq
        let s4 = &set[3]; // 4: Pop down, low eq
        let s5 = &set[4]; // 5: Up/down, high eq
        let s7 = &set[6]; // 7: Down/up, high eq
        let s9 = &set[8]; // 9: Baseline
        let s10 = &set[9]; // 10: Inverted yield curves
        let s12 = &set[11]; // 12: Deterministic valuation
        let s13 = &set[12]; // 13: Delayed pop up, high eq
        let s14 = &set[13]; // 14: Delayed pop up, low eq
        let s15 = &set[14]; // 15: Delayed pop down, high eq
        let s16 = &set[15]; // 16: Delayed pop down, low eq

        // Pop-up (#1) > Baseline (#9) > Pop-down (#3) at month 60 & 120; #1 & #2 share rates.
        assert!((rate_at(s1, 120, 120) - rate_at(s2, 120, 120)).abs() < 1e-12);
        assert!((rate_at(s3, 120, 120) - rate_at(s4, 120, 120)).abs() < 1e-12);
        assert!(rate_at(s1, 120, 120) > rate_at(s9, 120, 120) + 0.02);
        assert!(rate_at(s3, 120, 120) < rate_at(s9, 120, 120) - 0.02);

        // Scenario 7 (Down/up) moves opposite to Scenario 5 (Up/down):
        // Month 60: Scen 5 > Scen 9 > Scen 7; Month 120: Scen 7 > Scen 9 > Scen 5.
        assert!(rate_at(s5, 60, 120) > rate_at(s9, 60, 120) + 0.02);
        assert!(rate_at(s7, 60, 120) < rate_at(s9, 60, 120) - 0.02);
        assert!(rate_at(s7, 120, 120) > rate_at(s9, 120, 120) + 0.005);
        assert!(rate_at(s5, 120, 120) < rate_at(s9, 120, 120) - 0.005);

        // Scenario 10: yield curve inverts (`1Y > 20Y`) by month 24.
        let s10_1y = rate_at(s10, 24, 12);
        let s10_20y = rate_at(s10, 24, 240);
        assert!(
            s10_1y > s10_20y,
            "Scenario 10 month 24 should invert: 1Y={s10_1y:.5} vs 20Y={s10_20y:.5}"
        );

        // Scenario 12: declines over first 20 years (m=1..=240), then reverts upward in m=241..=360.
        let s12_t0 = rate_at(s12, 0, 120);
        let s12_240 = rate_at(s12, 240, 120);
        let s12_360 = rate_at(s12, 360, 120);
        assert!(
            s12_240 < s12_t0 - 0.015,
            "Scenario 12 20Y decline: t0={s12_t0:.5}, m240={s12_240:.5}"
        );
        assert!(
            s12_360 > s12_240 + 0.005,
            "Scenario 12 post-240m reversion: m240={s12_240:.5}, m360={s12_360:.5}"
        );

        // Scenarios 13–16: delayed Treasury shocks (zero through month 120, strong pop by month 240).
        for m in [1usize, 60, 120] {
            for &sc in &[s13, s14, s15, s16] {
                assert!(
                    (rate_at(sc, m, 120) - rate_at(s9, m, 120)).abs() < 1e-12,
                    "Delayed Pop Treasury must match baseline through month 120 (m={m})"
                );
            }
        }
        assert!(rate_at(s13, 240, 120) > rate_at(s9, 240, 120) + 0.03);
        assert!(rate_at(s15, 240, 120) < rate_at(s9, 240, 120) - 0.02);

        // Un-delayed equity parity: Scenarios 13 & 15 == Scenario 1; Scenarios 14 & 16 == Scenario 2.
        for m in 1..=360 {
            let eq1 = s1.months[m].equity_return.unwrap();
            let eq2 = s2.months[m].equity_return.unwrap();
            let eq9 = s9.months[m].equity_return.unwrap();
            let eq12 = s12.months[m].equity_return.unwrap();
            assert!((s13.months[m].equity_return.unwrap() - eq1).abs() < 1e-12);
            assert!((s15.months[m].equity_return.unwrap() - eq1).abs() < 1e-12);
            assert!((s14.months[m].equity_return.unwrap() - eq2).abs() < 1e-12);
            assert!((s16.months[m].equity_return.unwrap() - eq2).abs() < 1e-12);
            if m == 1 {
                assert!(eq1 > eq9 && eq9 > eq12 && eq12 > eq2);
            }
            // All 5 asset classes populated every month.
            for cl in [
                AssetClass::Equity,
                AssetClass::InternationalEquity,
                AssetClass::MoneyMarket,
                AssetClass::FixedIncome,
                AssetClass::Alternatives,
            ] {
                assert!(class_return(&s1.months[m], cl).is_finite());
            }
        }
    }

    #[test]
    fn goes_sert_16_matches_published_20260331_reference_checkpoints() {
        let Ok(ref_path) = std::env::var("GOES_SERT_REF_JSON") else {
            eprintln!("goes_sert_16 ref test: GOES_SERT_REF_JSON unset — skipping");
            return;
        };
        let Ok(raw) = std::fs::read_to_string(&ref_path) else {
            eprintln!("goes_sert_16 ref test: {ref_path} absent/unreadable — skipping");
            return;
        };

        let doc: serde_json::Value = serde_json::from_str(&raw).expect("valid reference JSON");
        let t0 = &doc["t0_row"];
        let spot_cols: [(u32, &str); 33] = [
            (1, "ust_1m_spot"),
            (3, "ust_3m_spot"),
            (6, "ust_6m_spot"),
            (12, "ust_1y_spot"),
            (24, "ust_2y_spot"),
            (36, "ust_3y_spot"),
            (48, "ust_4y_spot"),
            (60, "ust_5y_spot"),
            (72, "ust_6y_spot"),
            (84, "ust_7y_spot"),
            (96, "ust_8y_spot"),
            (108, "ust_9y_spot"),
            (120, "ust_10y_spot"),
            (132, "ust_11y_spot"),
            (144, "ust_12y_spot"),
            (156, "ust_13y_spot"),
            (168, "ust_14y_spot"),
            (180, "ust_15y_spot"),
            (192, "ust_16y_spot"),
            (204, "ust_17y_spot"),
            (216, "ust_18y_spot"),
            (228, "ust_19y_spot"),
            (240, "ust_20y_spot"),
            (252, "ust_21y_spot"),
            (264, "ust_22y_spot"),
            (276, "ust_23y_spot"),
            (288, "ust_24y_spot"),
            (300, "ust_25y_spot"),
            (312, "ust_26y_spot"),
            (324, "ust_27y_spot"),
            (336, "ust_28y_spot"),
            (348, "ust_29y_spot"),
            (360, "ust_30y_spot"),
        ];
        let obs_curve: Vec<(u32, f64)> = spot_cols
            .iter()
            .map(|&(m, k)| (m, t0[k].as_f64().expect("t0 spot value")))
            .collect();

        let cfg = GoesSertConfig::new(obs_curve, 600);
        let (ours, src) = PrescribedVm20Generator::goes_sert_16(&cfg).unwrap();
        assert_eq!(src, SertSetSource::Generated);

        let cp_tenors: [(u32, &str); 11] = [
            (1, "ust_1m_spot"),
            (3, "ust_3m_spot"),
            (6, "ust_6m_spot"),
            (12, "ust_1y_spot"),
            (24, "ust_2y_spot"),
            (36, "ust_3y_spot"),
            (60, "ust_5y_spot"),
            (84, "ust_7y_spot"),
            (120, "ust_10y_spot"),
            (240, "ust_20y_spot"),
            (360, "ust_30y_spot"),
        ];

        // Index Scenario 9 reference checkpoints by `time` so we can verify both
        // shock deltas `(scen_i - scen_9)` AND absolute curve levels.
        let checkpoints = doc["checkpoints"].as_array().expect("checkpoints array");
        let mut ref_s9: std::collections::HashMap<usize, &serde_json::Value> =
            std::collections::HashMap::new();
        for cp in checkpoints {
            if cp["scen"].as_u64() == Some(9)
                && let Some(t) = cp["time"].as_u64()
            {
                ref_s9.insert(t as usize, cp);
            }
        }

        let mut max_t0_bps = 0.0_f64;
        let mut max_shock_delta_bps = 0.0_f64;
        let mut max_long_abs_bps = 0.0_f64;

        for cp in checkpoints {
            let scen = cp["scen"].as_u64().unwrap() as usize;
            let time = cp["time"].as_u64().unwrap() as usize;
            if time > 600 {
                continue;
            }
            for &(tm, col) in &cp_tenors {
                let ref_y = cp[col].as_f64().unwrap();
                let our_y = rate_at(&ours[scen - 1], time, tm);
                let abs_bps = (our_y - ref_y).abs() * 1e4;
                if time == 0 {
                    max_t0_bps = max_t0_bps.max(abs_bps);
                }
                if tm >= 120 {
                    max_long_abs_bps = max_long_abs_bps.max(abs_bps);
                }
                if let Some(s9_cp) = ref_s9.get(&time) {
                    let ref_shock = ref_y - s9_cp[col].as_f64().unwrap();
                    let our_shock = our_y - rate_at(&ours[8], time, tm);
                    // Only compare unfloored shock deltas directly when neither leg is pinned
                    // at the 40bp GFF threshold (flooring depends on Scenario 9's short-end level).
                    if ref_y > GFF_K && our_y > GFF_K {
                        max_shock_delta_bps =
                            max_shock_delta_bps.max((our_shock - ref_shock).abs() * 1e4);
                    }
                }
            }
        }

        eprintln!(
            "goes_sert_16 vs Conning 2026-03-31 SERT checkpoints: \
             max_t0={max_t0_bps:.3} bps, max_shock_delta={max_shock_delta_bps:.1} bps, \
             max_long_tenor_abs={max_long_abs_bps:.1} bps"
        );
        assert!(
            max_t0_bps < 0.05,
            "TIME 0 curve reproduction mismatch: {max_t0_bps:.4} bps"
        );
        assert!(
            max_shock_delta_bps < 50.0,
            "SERT Treasury shock delta mismatch vs Conning 2026-03-31: {max_shock_delta_bps:.1} bps"
        );
        assert!(
            max_long_abs_bps < 85.0,
            "SERT long-tenor (10Y-30Y) absolute yield mismatch: {max_long_abs_bps:.1} bps"
        );
    }

    #[test]
    fn explicit_ultimate_curve_rejects_non_finite_and_zero_tenor_nodes() {
        let mut bad_nan = explicit_cfg();
        bad_nan.ultimate = UltimateCurve::Explicit(vec![(12, f64::NAN)]);
        assert!(build_ultimate(&bad_nan).is_err());

        let mut bad_tenor = explicit_cfg();
        bad_tenor.ultimate = UltimateCurve::Explicit(vec![(0, 0.04)]);
        assert!(build_ultimate(&bad_tenor).is_err());

        let mut bad_obs = explicit_cfg();
        bad_obs.observable_curve = vec![(0, 0.03)];
        assert!(validate(&bad_obs).is_err());
    }
}
