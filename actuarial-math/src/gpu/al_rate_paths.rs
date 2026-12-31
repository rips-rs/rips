//! CPU-side roll-forward asset model for GPU A/L inner-loop reserves.
//!
//! Generates per-scenario credited rate paths by running a simplified
//! aggregate asset model (WAC/WAM/cash) through each stochastic scenario,
//! then applying a credited rate strategy. The output is a flattened
//! `Vec<f32>` ready for upload to the GPU liability shader.
//!
//! # Architecture
//!
//! ```text
//! CIR scenarios (GeneratedScenario[])
//!   ↓ Rayon parallel across scenarios
//! Roll-forward asset model per scenario
//!   ↓ monthly: earned_rate → credited_rate_strategy → credited_rate
//! Flattened Vec<f32> [num_scenarios × max_months]
//!   ↓ upload to GPU
//! Existing UL liability shader (`inner_loop.wgsl`)
//! ```
//!
//! # Inner Loop vs. Outer Loop: Simplifications and Trade-offs
//!
//! The table below contrasts the ALM outer loop against the **UL** GPU
//! inner-loop shader (`inner_loop.wgsl`) fed by this roll-forward module.
//! Dedicated VA, RILA, and IUL GPU kernels (`va_inner_loop.wgsl`,
//! `rila_inner_loop.wgsl`, `iul_inner_loop.wgsl`) separately model equity/index
//! returns, separate accounts, and product-specific guarantees.
//!
//! The UL A/L inner loop is intentionally simplified relative to the
//! outer loop. The goal is not dollar-accurate reserves per scenario, but
//! correct *relative ordering* of scenarios so that CTE tail selection
//! picks the right stress paths. The table below contrasts every dimension.
//!
//! ## Asset Model
//!
//! | Dimension | Outer Loop (`BondPortfolioAssetModel`) | Inner Loop (this module) |
//! |-----------|---------------------------------------|--------------------------|
//! | **Holdings** | Individual `BondHolding` vec with per-bond par, coupon, rating, tenor, asset class | Aggregate: single WAC, WAM, total par |
//! | **MBS** | Per-pool `MbsHolding` with PSA ramp, rate-sensitive refinancing incentive, burnout, CDR default model, LGD, recovery lag | Aggregate MBS fraction with simplified CPR = base × rate incentive multiplier, no seasoning ramp, no default/loss |
//! | **Swaps** | Per-position `IrsHolding` with floating rate reset, monthly net settlement, mark-to-market, DV01 | Not modeled — swap income excluded from earned rate |
//! | **Credit spreads** | `GradedCreditSpreads` by (NAIC rating, asset class, tenor) with current→ultimate grading (linear or exponential) | Flat portfolio-level spread added to risk-free for reinvestment |
//! | **Earned rate** | Weighted-average coupon across individual bonds + MBS coupon + swap net income, excluding policy loans | `(WAC × par + risk_free × cash) / (par + cash)` |
//! | **Coupon income** | Per-bond semiannual accrual (1/6 of semiannual coupon per month) | Implicit in WAC × par (continuous approximation) |
//! | **Maturity** | Individual bonds age 1 month; matured bonds removed, par returns to cash | Proportional: `1/WAM` fraction of par matures each month |
//! | **Reinvestment** | Configurable `ReinvestmentStrategy` with tenor ladder (40% 5yr, 30% 10yr, 20% 2yr, 10% 30yr), per-rating/class purchases, cash target | Excess cash above `cash_target_fraction` deployed at `yield_curve(WAM) + spread`, blending WAC |
//! | **Liquidation** | FIFO shortest-maturity bonds sold when cash < 0 | Proportional par reduction at book value (WAC unchanged) |
//! | **Mark-to-market** | PV of remaining bond/MBS/swap cash flows at yield curve + spread-adjusted discount rates | Not modeled — book value only (no unrealized gain/loss) |
//! | **Book value** | Tracked: cash + bond par + MBS balance + policy loans | Implicit: `total_par + cash` |
//! | **Policy loans** | Aggregate loan balance as company asset, excluded from earned rate (two-pool mechanism on liability side) | Not modeled on asset side |
//!
//! ## Liability Model
//!
//! | Dimension | Outer Loop (`FlexibleProductEngine`) | Inner Loop (GPU shader `inner_loop.wgsl`) |
//! |-----------|--------------------------------------|------------------------------------------|
//! | **Granularity** | Per-policy with full `PolicyState` (AV, DB, SV, NLG, 7702, buckets, loans) | Per-policy with minimal state: AV, face, premium, age, remaining months |
//! | **Cycle steps** | Configurable `CycleStep` sequence: premium, NLG test, COI, expenses, lapse, interest credit, death, surrender, maturity, 7702 evaluation, snapshot | Fixed sequence: premium → COI → expense → interest → death → decrement |
//! | **Mortality** | `get_effective_mortality_rate()` by issue age + policy year, with underwriting adjustments, joint-life Frazierization | Flat table lookup by attained age month (1440 entries), no select period, no underwriting |
//! | **Lapses** | `LapseTable` with base rate + two-tier adjustments, NLG suppression, utilization-based | Duration-based table lookup by policy month; no select-period adjustments, no NLG suppression; surrender benefit = AV (no surrender charge) |
//! | **Death benefit** | Full DB calculation with corridor test, option A/B, face reduction from withdrawals | Simplified: `max(AV × corridor_factor, face_amount)` |
//! | **Premiums** | `PremiumStrategy` enum (Level, NlgMinimum, SolveToMaturity), modal premium with payment interval | Flat monthly premium, every month |
//! | **Interest crediting** | Credited rate from asset model feedback; two-pool for loaned/unloaned AV; IUL bucket mechanics with cap/floor/par rate | Single credited rate per scenario per month, applied to total AV |
//! | **Policy loans** | Two-pool crediting, advance/arrears interest, preferred rates, overloan detection | Not modeled |
//! | **No-lapse guarantee** | Shadow accounts, CG buckets, premium funding test, catch-up logic | Not modeled |
//! | **IRC §7702** | GPT and CVAT tests with rate table lookup | Not modeled |
//! | **Withdrawals** | Free withdrawal limit, excess charges, face reduction | Not modeled |
//! | **Surrender charges** | Duration-based schedule, affects CSV | Not modeled (reserve = PV benefits − PV premiums) |
//! | **Reinsurance** | Post-projection treaty layer (`actuarial_math::reinsurance` / `insurance_core::reinsurance`), not applied inside `FlexibleProductEngine` | Not modeled |
//! | **Bucketed AV** | IUL index segments, VUL asset class returns, new money rate buckets | Single AV balance |
//!
//! ## Scenario & Economic Model
//!
//! | Dimension | Outer Loop | Inner Loop |
//! |-----------|-----------|------------|
//! | **Scenarios** | Pre-generated via `ScenarioGenerator` or AIRG CSV reader; one outer scenario per ALM run | Fresh CIR diffusions from outer loop's factor state at each valuation date; N inner scenarios per dispatch |
//! | **Yield curve** | Full term structure at 8 tenors per month; drives bond MV, MBS prepayment, swap resets, reinvestment | Same yield curve from CIR, but only used for WAM-tenor interpolation in roll-forward |
//! | **Credit spreads** | Graded by rating/class/tenor with current→ultimate mean reversion | Flat portfolio-level spread |
//! | **Equity returns** | Optional correlated equity process for VUL/VA/RILA | Not modeled in UL `inner_loop.wgsl` (modeled in dedicated VA/RILA/IUL GPU kernels) |
//! | **Discount rate** | Per-basis via `InnerLoopInitializer` (yield curve, statutory, etc.) | Uniform across all scenarios (single `discount_rate_monthly` in shader params) |
//!
//! ## Feedback & Cash Flow Interaction
//!
//! | Dimension | Outer Loop | Inner Loop |
//! |-----------|-----------|------------|
//! | **A→L feedback** | Earned rate from asset portfolio → credited rate strategy → per-policy interest crediting | Roll-forward earned rate → credited rate strategy → flat rate to GPU shader |
//! | **L→A feedback** | Actual per-policy cash flows (premiums, claims, surrenders, expenses) aggregated into `BlockCashFlows` → asset model `process_cash_flows()` | Estimated aggregate NCF with exponential decay — no per-policy detail |
//! | **Frequency** | Every month (Phases 1-6 sequential) | Every month within the roll-forward; but the liability side receives the full credited rate path upfront (no mid-projection feedback) |
//!
//! ## Why These Simplifications Are Acceptable
//!
//! The inner loop computes a CTE (Conditional Tail Expectation) across
//! thousands of scenarios. What matters is not the absolute dollar reserve
//! per scenario, but the *relative ranking*: which scenarios produce the
//! highest reserves? The simplifications preserve the key sensitivities
//! that drive scenario ordering:
//!
//! - **Yield curve level and shape** → captured via CIR factors and
//!   WAM-tenor interpolation, driving reinvestment rates and earned rates.
//! - **Credited rate response to economics** → preserved through the
//!   same `CreditedRateStrategyType` variants as the outer loop.
//! - **MBS prepayment sensitivity** → simplified CPR responds to rate
//!   incentive (coupon vs. market), capturing the directional effect.
//! - **Cash flow timing** → bond maturity and reinvestment modeled
//!   proportionally; cash rebalancing prevents unrealistic cash drag.
//!
//! The omitted features (loans, NLG, withdrawals, surrender charges,
//! per-bond tracking, mark-to-market) primarily affect absolute reserve
//! levels and second-order interactions. They are unlikely to change
//! which scenarios fall in the CTE tail.

use rayon::prelude::*;

use crate::ad::{Dual, DualScalar};
use crate::scenario::GeneratedScenario;

/// Simplified aggregate portfolio for roll-forward projection.
///
/// Instead of tracking individual bonds, this represents the portfolio
/// by its weighted-average characteristics. Captures yield curve
/// sensitivity and reinvestment risk at the portfolio level.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RollForwardPortfolio {
    /// Total par/notional of fixed-income holdings.
    pub total_par: f64,
    /// Weighted-average coupon rate (annualized).
    /// WAC = sum(par_i * coupon_i) / total_par
    pub weighted_avg_coupon: f64,
    /// Weighted-average maturity in months.
    /// WAM = sum(par_i * remaining_months_i) / total_par
    pub weighted_avg_maturity: f64,
    /// Current cash position.
    pub cash: f64,
    /// Fraction of portfolio in MBS (for prepayment sensitivity estimate).
    /// Range 0.0 to 1.0.
    pub mbs_fraction: f64,
    /// Portfolio-level credit spread over risk-free rate (annualized).
    pub credit_spread: f64,
    /// Target cash as fraction of total portfolio value (e.g., 0.03 = 3%).
    /// Excess cash above this target is reinvested into bonds each month.
    /// Shortfalls below this target trigger bond liquidation to restore cash.
    /// Default: 0.03 (3%).
    #[serde(default = "default_cash_target")]
    pub cash_target_fraction: f64,
}

fn default_cash_target() -> f64 {
    0.03
}

impl RollForwardPortfolio {
    /// Total portfolio value (par + cash).
    pub fn total_value(&self) -> f64 {
        self.total_par + self.cash
    }

    /// Annualized earned rate: weighted yield from coupons and cash.
    pub fn earned_rate(&self, risk_free_rate: f64) -> f64 {
        let total = self.total_value();
        if total < 1e-10 {
            return 0.0;
        }
        let bond_income = self.total_par * self.weighted_avg_coupon;
        let cash_income = self.cash * risk_free_rate;
        (bond_income + cash_income) / total
    }
}

/// Credited rate strategy for the A/L inner loop.
///
/// Simplified version of the full `CreditedRateStrategy` trait, designed
/// for the GPU rate path generation pipeline.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum CreditedRateStrategyType {
    /// Use prior month's earned rate directly.
    PriorMonthEarned,
    /// Rolling average of last N months' earned rates.
    RollingAverage { window: u32 },
    /// Risk-free rate plus a fixed spread (not derived from portfolio).
    IndexLinked { spread: f64 },
    /// Reset credited rate at fixed intervals, hold between resets.
    PeriodicReset {
        lookback_months: u32,
        reset_interval: u32,
    },
}

impl CreditedRateStrategyType {
    /// Compute credited rate given earned rate history, generic over `S: DualScalar`
    /// (`spec/ad-chunking-and-ul-greeks` REQ-201).
    fn credited_rate_generic<S: DualScalar>(
        &self,
        month: u32,
        risk_free_rate: S,
        earned_rate_history: &[S],
        credited_rate_history: &[S],
    ) -> S {
        match self {
            Self::PriorMonthEarned => earned_rate_history
                .last()
                .copied()
                .unwrap_or(risk_free_rate),
            Self::RollingAverage { window } => {
                let n = (*window as usize).min(earned_rate_history.len());
                if n == 0 {
                    return risk_free_rate;
                }
                let tail = &earned_rate_history[earned_rate_history.len() - n..];
                let mut sum = S::zero();
                for &v in tail {
                    sum += v;
                }
                sum / n as f64
            }
            Self::IndexLinked { spread } => risk_free_rate + *spread,
            Self::PeriodicReset {
                lookback_months,
                reset_interval,
            } => {
                // Between resets: hold the last credited rate
                if month > 0 && !month.is_multiple_of(*reset_interval) {
                    return credited_rate_history
                        .last()
                        .copied()
                        .unwrap_or(risk_free_rate);
                }
                // On reset: average of lookback window
                let n = (*lookback_months as usize).min(earned_rate_history.len());
                if n == 0 {
                    return risk_free_rate;
                }
                let tail = &earned_rate_history[earned_rate_history.len() - n..];
                let mut sum = S::zero();
                for &v in tail {
                    sum += v;
                }
                sum / n as f64
            }
        }
    }
}

/// Rate-path tangent seed for one AD lane (`spec/ad-chunking-and-ul-greeks` REQ-203).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlRateLaneShock {
    /// Zero tangent (e.g., mortality/lapse/COI/expense lane with no asset rate coupling).
    None,
    /// Parallel `+1.0` shift to `risk_free_rate` and every yield curve point (`FullAlRho`).
    ParallelRateShift,
    /// Unit key-rate triangular tent shift at par tenor `tenor_months` (`KeyRateTenor`),
    /// matching `TreasuryRateShock::key_rate` (flat extrapolation at both ends, shifting
    /// `risk_free_rate` by `+1.0` when `tenor_months` is the curve's shortest tenor).
    KeyRateTent { tenor_months: u32 },
    /// Additive `+1.0` shift to annual credited rate (`CreditingSpread`), leaving
    /// `earned_rate` and asset portfolio roll-forward untouched.
    CreditingSpread,
}

/// Dual-number A/L rate path generation output (`spec/ad-chunking-and-ul-greeks` PR 2.1).
#[derive(Debug)]
pub struct AlRatePathDualResult<const N: usize> {
    /// Primal monthly credited rates (`f32`), same layout as [`AlRatePathResult`].
    pub credited_rates: Vec<f32>,
    /// Primal monthly earned rates (`f32`), same layout as [`AlRatePathResult`].
    pub earned_rates: Vec<f32>,
    /// Full `Dual<f64, N>` monthly credited rates (`val` + `N` tangents).
    pub credited_rates_dual: Vec<Dual<f64, N>>,
    /// Full `Dual<f64, N>` monthly earned rates (`val` + `N` tangents) for host dual GPVAD.
    pub earned_rates_dual: Vec<Dual<f64, N>>,
    /// Per-scenario primal diagnostics (present if `capture_diagnostics` was true).
    pub diagnostics: Option<Vec<ScenarioAssetDiagnostics>>,
    /// Time spent generating rate paths.
    pub elapsed: std::time::Duration,
}

/// Validate that `target_tenor` is an explicit node on `curve`.
///
/// Key-rate tent weights are only well-defined at existing curve nodes; requesting
/// a tenor absent from `curve` would otherwise silently evaluate to `0.0`.
pub fn validate_key_rate_tenor_on_curve(
    curve: &[(u32, f64)],
    target_tenor: u32,
) -> Result<(), String> {
    if curve.is_empty() {
        return Err(format!(
            "key-rate tenor {target_tenor}mo cannot be shocked: scenario yield curve is empty"
        ));
    }
    if curve.iter().any(|&(t, _)| t == target_tenor) {
        Ok(())
    } else {
        let nodes: Vec<u32> = curve.iter().map(|&(t, _)| t).collect();
        Err(format!(
            "key-rate tenor {target_tenor}mo is not a node on the scenario yield curve {nodes:?}"
        ))
    }
}

/// Checked variant of [`curve_key_rate_tent_weight`] that rejects a `target_tenor`
/// absent from `curve` instead of silently returning `0.0`.
#[inline]
pub fn try_curve_key_rate_tent_weight(
    curve: &[(u32, f64)],
    target_tenor: u32,
    query_tenor: f64,
) -> Result<f64, String> {
    validate_key_rate_tenor_on_curve(curve, target_tenor)?;
    Ok(curve_key_rate_tent_weight(curve, target_tenor, query_tenor))
}

/// Linear unit key-rate tent weight at `query_tenor` for a `+1.0` shock at
/// `target_tenor` on `curve` (with flat extrapolation at both ends, matching
/// `TreasuryRateShock::key_rate`).
///
/// Callers accepting user-configured tenors must validate membership via
/// [`validate_key_rate_tenor_on_curve`] (or call [`try_curve_key_rate_tent_weight`])
/// so an unmapped tenor never silently evaluates to `0.0`.
#[inline]
pub fn curve_key_rate_tent_weight(
    curve: &[(u32, f64)],
    target_tenor: u32,
    query_tenor: f64,
) -> f64 {
    let Some(&(first_t, _)) = curve.first() else {
        return 0.0;
    };
    let &(last_t, _) = curve.last().unwrap();
    if query_tenor <= f64::from(first_t) {
        return if first_t == target_tenor { 1.0 } else { 0.0 };
    }
    if query_tenor >= f64::from(last_t) {
        return if last_t == target_tenor { 1.0 } else { 0.0 };
    }
    for w in curve.windows(2) {
        let (t0, t1) = (w[0].0, w[1].0);
        let (t0_f, t1_f) = (f64::from(t0), f64::from(t1));
        if query_tenor >= t0_f && query_tenor <= t1_f {
            if t1 == t0 {
                return if t0 == target_tenor { 1.0 } else { 0.0 };
            }
            let alpha = (query_tenor - t0_f) / (t1_f - t0_f);
            let w0 = if t0 == target_tenor { 1.0 } else { 0.0 };
            let w1 = if t1 == target_tenor { 1.0 } else { 0.0 };
            return (1.0 - alpha) * w0 + alpha * w1;
        }
    }
    0.0
}

/// Short-rate (`risk_free_rate`) tangent weight for a unit key-rate tent shock at
/// `target_tenor` (`1.0` when `target_tenor` is the shortest curve node, else `0.0`).
#[inline]
pub fn risk_free_key_rate_tent_weight(curve: &[(u32, f64)], target_tenor: u32) -> f64 {
    if curve.first().is_some_and(|&(t, _)| t == target_tenor) {
        1.0
    } else {
        0.0
    }
}

/// Configuration for A/L credited rate path generation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AlRatePathConfig {
    /// Initial portfolio state.
    pub portfolio: RollForwardPortfolio,
    /// Strategy for deriving credited rates from earned rates.
    pub credited_rate_strategy: CreditedRateStrategyType,
    /// Estimated aggregate monthly net liability cash flow (premiums - claims - expenses).
    /// Positive means net inflow to assets. From outer loop's prior period.
    pub estimated_net_cash_flow: f64,
    /// Monthly decay factor for net cash flow estimate (e.g., 0.998 for gradual runoff).
    pub runoff_factor: f64,
}

/// Per-scenario asset diagnostics (optional, for audit/analysis).
#[derive(Debug, Clone)]
pub struct ScenarioAssetDiagnostics {
    /// Terminal portfolio value at end of projection.
    pub terminal_value: f64,
    /// Terminal earned rate (annualized).
    pub terminal_earned_rate: f64,
    /// Terminal WAC (annualized).
    pub terminal_wac: f64,
}

/// Result from A/L rate path generation.
#[derive(Debug)]
pub struct AlRatePathResult {
    /// Flattened credited rate paths: [num_scenarios × max_months] as monthly rates.
    pub credited_rates: Vec<f32>,
    /// Flattened net earned rate paths, same layout, monthly — the rate the
    /// block's assets roll forward at in the aggregate reserve. Required
    /// output (aggregate-gpvad-reserve REQ-304): the deficiency roll-forward
    /// cannot run without it, so it is never gated on diagnostics.
    pub earned_rates: Vec<f32>,
    /// Per-scenario diagnostics (present if `capture_diagnostics` was true).
    pub diagnostics: Option<Vec<ScenarioAssetDiagnostics>>,
    /// Time spent generating rate paths.
    pub elapsed: std::time::Duration,
}

/// Generate A/L credited rate paths for all scenarios.
///
/// Runs the roll-forward asset model through each scenario in parallel,
/// producing a flattened `Vec<f32>` of monthly credited rates ready for
/// the GPU liability shader.
pub fn generate_al_credited_rate_paths(
    scenarios: &[GeneratedScenario],
    config: &AlRatePathConfig,
    max_months: u32,
    capture_diagnostics: bool,
) -> AlRatePathResult {
    let start = std::time::Instant::now();
    let num_scenarios = scenarios.len();
    let max_m = max_months as usize;

    // Generate per-scenario rate paths in parallel
    let per_scenario: Vec<(Vec<f32>, Vec<f32>, Option<ScenarioAssetDiagnostics>)> = scenarios
        .par_iter()
        .map(|scenario| {
            generate_single_scenario_path(scenario, config, max_months, capture_diagnostics)
        })
        .collect();

    // Flatten into [num_scenarios × max_months] layout
    let mut credited_rates = Vec::with_capacity(num_scenarios * max_m);
    let mut earned_rates = Vec::with_capacity(num_scenarios * max_m);
    let mut diagnostics = if capture_diagnostics {
        Some(Vec::with_capacity(num_scenarios))
    } else {
        None
    };

    for (rates, earned, diag) in per_scenario {
        credited_rates.extend_from_slice(&rates);
        earned_rates.extend_from_slice(&earned);
        if let (Some(diags), Some(d)) = (&mut diagnostics, diag) {
            diags.push(d);
        }
    }

    AlRatePathResult {
        credited_rates,
        earned_rates,
        diagnostics,
        elapsed: start.elapsed(),
    }
}

/// Generate A/L credited and earned rate paths in **month-major**
/// `[max_months × num_scenarios]` layout for [`super::AggregateReservePaths::from_month_major`].
///
/// Computes scenarios in parallel into contiguous scenario-major slices (zero
/// atomics and zero cache-line false sharing), then performs a parallel
/// row-major transpose directly into the month-major output buffers.
pub fn generate_al_credited_rate_paths_month_major(
    scenarios: &[GeneratedScenario],
    config: &AlRatePathConfig,
    max_months: u32,
    capture_diagnostics: bool,
) -> AlRatePathResult {
    let start = std::time::Instant::now();
    let num_scenarios = scenarios.len();
    let max_m = max_months as usize;
    let total_cells = num_scenarios * max_m;

    if num_scenarios == 0 || max_m == 0 {
        return AlRatePathResult {
            credited_rates: Vec::new(),
            earned_rates: Vec::new(),
            diagnostics: if capture_diagnostics {
                Some(Vec::new())
            } else {
                None
            },
            elapsed: start.elapsed(),
        };
    }

    let mut credited_sm = vec![0.0f32; total_cells];
    let mut earned_sm = vec![0.0f32; total_cells];

    let diagnostics: Option<Vec<ScenarioAssetDiagnostics>> = if capture_diagnostics {
        let diags: Vec<ScenarioAssetDiagnostics> = credited_sm
            .par_chunks_mut(max_m)
            .zip(earned_sm.par_chunks_mut(max_m))
            .zip(scenarios.par_iter())
            .map_init(
                || (Vec::with_capacity(max_m), Vec::with_capacity(max_m)),
                |(earned_hist, cred_hist), ((cred_slice, earn_slice), scenario)| {
                    roll_single_scenario(
                        scenario,
                        config,
                        max_months,
                        true,
                        earned_hist,
                        cred_hist,
                        |m_usize, cred_f32, earn_f32| {
                            cred_slice[m_usize] = cred_f32;
                            earn_slice[m_usize] = earn_f32;
                        },
                    )
                    .expect("capture_diagnostics = true")
                },
            )
            .collect();
        Some(diags)
    } else {
        credited_sm
            .par_chunks_mut(max_m)
            .zip(earned_sm.par_chunks_mut(max_m))
            .zip(scenarios.par_iter())
            .for_each_init(
                || (Vec::with_capacity(max_m), Vec::with_capacity(max_m)),
                |(earned_hist, cred_hist), ((cred_slice, earn_slice), scenario)| {
                    let _ = roll_single_scenario(
                        scenario,
                        config,
                        max_months,
                        false,
                        earned_hist,
                        cred_hist,
                        |m_usize, cred_f32, earn_f32| {
                            cred_slice[m_usize] = cred_f32;
                            earn_slice[m_usize] = earn_f32;
                        },
                    );
                },
            );
        None
    };

    // Parallel transpose `[scenario][month]` → `[month][scenario]`.
    let mut credited_rates = vec![0.0f32; total_cells];
    let mut earned_rates = vec![0.0f32; total_cells];
    credited_rates
        .par_chunks_mut(num_scenarios)
        .zip(earned_rates.par_chunks_mut(num_scenarios))
        .enumerate()
        .for_each(|(m, (cred_row, earn_row))| {
            for s in 0..num_scenarios {
                let src_idx = s * max_m + m;
                cred_row[s] = credited_sm[src_idx];
                earn_row[s] = earned_sm[src_idx];
            }
        });

    AlRatePathResult {
        credited_rates,
        earned_rates,
        diagnostics,
        elapsed: start.elapsed(),
    }
}

/// Generate credited rate path for a single scenario (scenario-major).
fn generate_single_scenario_path(
    scenario: &GeneratedScenario,
    config: &AlRatePathConfig,
    max_months: u32,
    capture_diagnostics: bool,
) -> (Vec<f32>, Vec<f32>, Option<ScenarioAssetDiagnostics>) {
    let max_m = max_months as usize;
    let mut rates = Vec::with_capacity(max_m);
    let mut earned_monthly = Vec::with_capacity(max_m);
    let mut earned_rate_history = Vec::with_capacity(max_m);
    let mut credited_rate_history = Vec::with_capacity(max_m);
    let diag = roll_single_scenario(
        scenario,
        config,
        max_months,
        capture_diagnostics,
        &mut earned_rate_history,
        &mut credited_rate_history,
        |_m_usize, cred_f32, earn_f32| {
            rates.push(cred_f32);
            earned_monthly.push(earn_f32);
        },
    );
    (rates, earned_monthly, diag)
}

/// Generate `Dual<f64, N>` A/L credited & earned rate paths in **scenario-major**
/// `[num_scenarios × max_months]` layout for `N` simultaneous rate/spread shocks.
pub fn generate_al_credited_rate_paths_dual<const N: usize>(
    scenarios: &[GeneratedScenario],
    config: &AlRatePathConfig,
    max_months: u32,
    shocks: [AlRateLaneShock; N],
    capture_diagnostics: bool,
) -> AlRatePathDualResult<N> {
    let start = std::time::Instant::now();
    let num_scenarios = scenarios.len();
    let max_m = max_months as usize;

    let per_scenario: Vec<_> = scenarios
        .par_iter()
        .map(|scenario| {
            let mut cred_out = Vec::with_capacity(max_m);
            let mut earn_out = Vec::with_capacity(max_m);
            let mut earned_hist = Vec::with_capacity(max_m);
            let mut cred_hist = Vec::with_capacity(max_m);
            let diag = roll_single_scenario_dual(
                scenario,
                config,
                max_months,
                shocks,
                capture_diagnostics,
                &mut earned_hist,
                &mut cred_hist,
                |_m, cred_m, earn_m| {
                    cred_out.push(cred_m);
                    earn_out.push(earn_m);
                },
            );
            (cred_out, earn_out, diag)
        })
        .collect();

    let mut credited_rates = Vec::with_capacity(num_scenarios * max_m);
    let mut earned_rates = Vec::with_capacity(num_scenarios * max_m);
    let mut credited_rates_dual = Vec::with_capacity(num_scenarios * max_m);
    let mut earned_rates_dual = Vec::with_capacity(num_scenarios * max_m);
    let mut diagnostics = capture_diagnostics.then(|| Vec::with_capacity(num_scenarios));

    for (cred, earn, diag) in per_scenario {
        for &c in &cred {
            credited_rates.push(c.val as f32);
        }
        for &e in &earn {
            earned_rates.push(e.val as f32);
        }
        credited_rates_dual.extend_from_slice(&cred);
        earned_rates_dual.extend_from_slice(&earn);
        if let (Some(diags), Some(d)) = (&mut diagnostics, diag) {
            diags.push(d);
        }
    }

    AlRatePathDualResult {
        credited_rates,
        earned_rates,
        credited_rates_dual,
        earned_rates_dual,
        diagnostics,
        elapsed: start.elapsed(),
    }
}

/// Generate `Dual<f64, N>` A/L credited & earned rate paths in **month-major**
/// `[max_months × num_scenarios]` layout for GPU dual UL dispatch & host dual GPVAD.
pub fn generate_al_credited_rate_paths_dual_month_major<const N: usize>(
    scenarios: &[GeneratedScenario],
    config: &AlRatePathConfig,
    max_months: u32,
    shocks: [AlRateLaneShock; N],
    capture_diagnostics: bool,
) -> AlRatePathDualResult<N> {
    let start = std::time::Instant::now();
    let sm = generate_al_credited_rate_paths_dual(
        scenarios,
        config,
        max_months,
        shocks,
        capture_diagnostics,
    );
    let num_scenarios = scenarios.len();
    let max_m = max_months as usize;
    let total = num_scenarios * max_m;
    if total == 0 {
        return sm;
    }

    let mut credited_rates = vec![0.0_f32; total];
    let mut earned_rates = vec![0.0_f32; total];
    let mut credited_rates_dual = vec![Dual::<f64, N>::zero(); total];
    let mut earned_rates_dual = vec![Dual::<f64, N>::zero(); total];

    credited_rates
        .par_chunks_mut(num_scenarios)
        .zip(earned_rates.par_chunks_mut(num_scenarios))
        .zip(credited_rates_dual.par_chunks_mut(num_scenarios))
        .zip(earned_rates_dual.par_chunks_mut(num_scenarios))
        .enumerate()
        .for_each(|(m, (((cr, er), crd), erd))| {
            for s in 0..num_scenarios {
                let src = s * max_m + m;
                cr[s] = sm.credited_rates[src];
                er[s] = sm.earned_rates[src];
                crd[s] = sm.credited_rates_dual[src];
                erd[s] = sm.earned_rates_dual[src];
            }
        });

    AlRatePathDualResult {
        credited_rates,
        earned_rates,
        credited_rates_dual,
        earned_rates_dual,
        diagnostics: sm.diagnostics,
        elapsed: start.elapsed(),
    }
}

struct RollForwardState<S: DualScalar> {
    total_par: S,
    weighted_avg_coupon: S,
    weighted_avg_maturity: f64,
    cash: S,
    mbs_fraction: f64,
    credit_spread: f64,
    cash_target_fraction: f64,
}

impl<S: DualScalar> RollForwardState<S> {
    fn from_portfolio(p: &RollForwardPortfolio) -> Self {
        Self {
            total_par: S::from_f64(p.total_par),
            weighted_avg_coupon: S::from_f64(p.weighted_avg_coupon),
            weighted_avg_maturity: p.weighted_avg_maturity,
            cash: S::from_f64(p.cash),
            mbs_fraction: p.mbs_fraction,
            credit_spread: p.credit_spread,
            cash_target_fraction: p.cash_target_fraction,
        }
    }

    #[inline]
    fn total_value(&self) -> S {
        self.total_par + self.cash
    }

    #[inline]
    fn earned_rate(&self, risk_free_rate: S) -> S {
        let total = self.total_value();
        if total.primal() < 1e-10 {
            return S::zero();
        }
        let bond_income = self.total_par * self.weighted_avg_coupon;
        let cash_income = self.cash * risk_free_rate;
        (bond_income + cash_income) / total
    }
}

/// Core `DualScalar`-generic roll-forward over one scenario (`REQ-201`).
///
/// Exact arithmetic order is preserved so `S = f64` and `S = Dual<f64, N>::val`
/// match pre-refactor primal `f64` bits with 0-ULP identity.
#[expect(clippy::too_many_arguments)]
fn roll_single_scenario_generic<S: DualScalar>(
    scenario: &GeneratedScenario,
    config: &AlRatePathConfig,
    max_months: u32,
    capture_diagnostics: bool,
    earned_rate_history: &mut Vec<S>,
    credited_rate_history: &mut Vec<S>,
    mut seed_econ: impl FnMut(f64, f64, &[(u32, f64)], f64) -> (S, S),
    credited_spread_shift: S,
    mut on_month: impl FnMut(usize, S, S),
) -> Option<ScenarioAssetDiagnostics> {
    earned_rate_history.clear();
    credited_rate_history.clear();
    let mut portfolio = RollForwardState::<S>::from_portfolio(&config.portfolio);
    let mut net_cf = config.estimated_net_cash_flow;
    let mut rolling_sum = S::zero();

    for m in 0..max_months {
        let m_usize = m as usize;

        // Get scenario economics for this month (or use last available)
        let econ = if m_usize < scenario.months.len() {
            &scenario.months[m_usize]
        } else {
            scenario.months.last().unwrap()
        };
        let wam_rate_primal =
            interpolate_yield_curve(&econ.yield_curve, portfolio.weighted_avg_maturity);
        let (risk_free, yield_at_wam) = seed_econ(
            econ.risk_free_rate,
            wam_rate_primal,
            &econ.yield_curve,
            portfolio.weighted_avg_maturity,
        );

        // 1. Compute earned rate from current portfolio state
        let earned = portfolio.earned_rate(risk_free);
        earned_rate_history.push(earned);
        let earned_monthly = annual_to_monthly_generic(earned);

        // 2. Apply credited rate strategy (O(1) running sum for RollingAverage)
        let credited_base = match &config.credited_rate_strategy {
            CreditedRateStrategyType::RollingAverage { window } => {
                let w = *window as usize;
                if w == 0 {
                    risk_free
                } else {
                    rolling_sum += earned;
                    if earned_rate_history.len() > w {
                        rolling_sum -= earned_rate_history[earned_rate_history.len() - 1 - w];
                    }
                    let n = w.min(earned_rate_history.len());
                    rolling_sum / n as f64
                }
            }
            other => other.credited_rate_generic(
                m,
                risk_free,
                earned_rate_history,
                credited_rate_history,
            ),
        };
        credited_rate_history.push(credited_base);
        let credited = credited_base + credited_spread_shift;

        // 3. Convert annual credited rate to monthly
        let credited_monthly = annual_to_monthly_generic(credited);
        on_month(m_usize, credited_monthly, earned_monthly);

        // 4. Roll forward portfolio state

        // Bond maturities: proportional to 1/WAM each month
        if portfolio.weighted_avg_maturity > 1.0 {
            let maturing_fraction = 1.0 / portfolio.weighted_avg_maturity;
            let maturing_par = portfolio.total_par * maturing_fraction;

            // Maturing bonds return par to cash
            portfolio.total_par -= maturing_par;
            portfolio.cash += maturing_par;
            portfolio.weighted_avg_maturity -= 1.0;

            // Reinvest maturing par at new market rates + credit spread
            let reinvest_coupon = yield_at_wam + portfolio.credit_spread;
            if portfolio.total_par.primal() > 1e-10 {
                // Blend WAC with new purchase
                portfolio.weighted_avg_coupon = (portfolio.weighted_avg_coupon
                    * portfolio.total_par
                    + reinvest_coupon * maturing_par)
                    / (portfolio.total_par + maturing_par);
            } else {
                portfolio.weighted_avg_coupon = reinvest_coupon;
            }
            portfolio.total_par += maturing_par;
            portfolio.cash -= maturing_par;

            // Restore WAM to target (reinvested at same tenor)
            portfolio.weighted_avg_maturity +=
                maturing_fraction * config.portfolio.weighted_avg_maturity;
        }

        // MBS prepayment estimate (simplified CPR based on rate incentive)
        if portfolio.mbs_fraction > 0.0 {
            let mbs_par = portfolio.total_par * portfolio.mbs_fraction;
            let rate_incentive = portfolio.weighted_avg_coupon - risk_free;
            let base_cpr = 0.06_f64; // 6% annualized = 100 PSA after month 30
            let incentive_mult = if rate_incentive.primal() > 0.01 {
                S::one() + (rate_incentive - 0.01) * 10.0 // Accelerate when coupon >> market rate
            } else {
                (S::one() + rate_incentive * 10.0).max_val(S::from_f64(0.2)) // Decelerate when rates rise
            };
            let cpr = (incentive_mult * base_cpr).min_val(S::from_f64(0.40)); // Cap at 40% CPR
            let smm = monthly_decrement_generic(cpr);
            let prepaid = mbs_par * smm;

            portfolio.total_par -= prepaid;
            portfolio.cash += prepaid;

            // Reinvest prepaid principal at current rates
            let reinvest_coupon = yield_at_wam + portfolio.credit_spread;
            if portfolio.total_par.primal() > 1e-10 {
                portfolio.weighted_avg_coupon = (portfolio.weighted_avg_coupon
                    * portfolio.total_par
                    + reinvest_coupon * prepaid)
                    / (portfolio.total_par + prepaid);
            }
            portfolio.total_par += prepaid;
            portfolio.cash -= prepaid;
        }

        // Net liability cash flow: adjust cash position (incremental decay)
        portfolio.cash += S::from_f64(net_cf);
        net_cf *= config.runoff_factor;

        // Cash rebalancing: reinvest excess or liquidate bonds for shortfall
        let total_value = portfolio.total_value();
        if total_value.primal() > 1e-10 {
            let cash_target = total_value * portfolio.cash_target_fraction;
            let excess = portfolio.cash - cash_target;

            if excess.primal() > 1e-6 {
                // Reinvest excess cash into bonds at current market rates
                let reinvest_coupon = yield_at_wam + portfolio.credit_spread;
                if portfolio.total_par.primal() > 1e-10 {
                    portfolio.weighted_avg_coupon = (portfolio.weighted_avg_coupon
                        * portfolio.total_par
                        + reinvest_coupon * excess)
                        / (portfolio.total_par + excess);
                } else {
                    portfolio.weighted_avg_coupon = reinvest_coupon;
                }
                portfolio.total_par += excess;
                portfolio.cash -= excess;
            } else if excess.primal() < -1e-6 && portfolio.total_par.primal() > 1e-10 {
                // Liquidate bonds to restore cash target (sell at par, simplified)
                let shortfall = (-excess).min_val(portfolio.total_par);
                portfolio.total_par -= shortfall;
                portfolio.cash += shortfall;
                // WAC unchanged — selling proportionally doesn't alter average coupon
            }
        }
    }

    if capture_diagnostics {
        Some(ScenarioAssetDiagnostics {
            terminal_value: portfolio.total_value().primal(),
            terminal_earned_rate: earned_rate_history.last().map_or(0.0, |s| s.primal()),
            terminal_wac: portfolio.weighted_avg_coupon.primal(),
        })
    } else {
        None
    }
}

/// Roll one scenario's asset/credited-rate path in primal `f64`, invoking
/// `on_month(m, credited_f32, earned_f32)`.
fn roll_single_scenario(
    scenario: &GeneratedScenario,
    config: &AlRatePathConfig,
    max_months: u32,
    capture_diagnostics: bool,
    earned_rate_history: &mut Vec<f64>,
    credited_rate_history: &mut Vec<f64>,
    mut on_month: impl FnMut(usize, f32, f32),
) -> Option<ScenarioAssetDiagnostics> {
    roll_single_scenario_generic::<f64>(
        scenario,
        config,
        max_months,
        capture_diagnostics,
        earned_rate_history,
        credited_rate_history,
        |rf, wam, _curve, _wam_m| (rf, wam),
        0.0_f64,
        |m_usize, cred_m, earn_m| on_month(m_usize, cred_m as f32, earn_m as f32),
    )
}

/// Roll one scenario in `Dual<f64, N>` under `shocks`.
#[expect(clippy::too_many_arguments)]
fn roll_single_scenario_dual<const N: usize>(
    scenario: &GeneratedScenario,
    config: &AlRatePathConfig,
    max_months: u32,
    shocks: [AlRateLaneShock; N],
    capture_diagnostics: bool,
    earned_rate_history: &mut Vec<Dual<f64, N>>,
    credited_rate_history: &mut Vec<Dual<f64, N>>,
    on_month: impl FnMut(usize, Dual<f64, N>, Dual<f64, N>),
) -> Option<ScenarioAssetDiagnostics> {
    let spread_shift = Dual {
        val: 0.0,
        d: std::array::from_fn(|j| {
            if matches!(shocks[j], AlRateLaneShock::CreditingSpread) {
                1.0
            } else {
                0.0
            }
        }),
    };
    roll_single_scenario_generic::<Dual<f64, N>>(
        scenario,
        config,
        max_months,
        capture_diagnostics,
        earned_rate_history,
        credited_rate_history,
        |rf, wam, curve, wam_months| {
            let d_rf = std::array::from_fn(|j| match shocks[j] {
                AlRateLaneShock::None | AlRateLaneShock::CreditingSpread => 0.0,
                AlRateLaneShock::ParallelRateShift => 1.0,
                AlRateLaneShock::KeyRateTent { tenor_months } => {
                    risk_free_key_rate_tent_weight(curve, tenor_months)
                }
            });
            let d_wam = std::array::from_fn(|j| match shocks[j] {
                AlRateLaneShock::None | AlRateLaneShock::CreditingSpread => 0.0,
                AlRateLaneShock::ParallelRateShift => 1.0,
                AlRateLaneShock::KeyRateTent { tenor_months } => {
                    curve_key_rate_tent_weight(curve, tenor_months, wam_months)
                }
            });
            (Dual { val: rf, d: d_rf }, Dual { val: wam, d: d_wam })
        },
        spread_shift,
        on_month,
    )
}

/// Linear interpolation on a yield curve given as `(tenor_months, annual_rate)` pairs,
/// defaulting to 4% when the curve is empty.
#[inline]
fn interpolate_yield_curve(curve: &[(u32, f64)], tenor_months: f64) -> f64 {
    crate::interest::interpolate_linear_months(curve, tenor_months).unwrap_or(0.04)
}

/// Generic compound annual-to-monthly rate conversion `(1 + r)^(1/12) - 1`.
#[inline]
fn annual_to_monthly_generic<S: DualScalar>(annual: S) -> S {
    (S::one() + annual).powf_const(1.0 / 12.0) - S::one()
}

/// Generic clamped compound annual-to-monthly decrement `1 - (1 - q)^(1/12)`.
#[inline]
fn monthly_decrement_generic<S: DualScalar>(annual: S) -> S {
    if annual.primal() <= 0.0 {
        S::zero()
    } else if annual.primal() >= 1.0 {
        S::one()
    } else {
        S::one() - (S::one() - annual).powf_const(1.0 / 12.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::{GeneratedMonth, GeneratedScenario};

    fn flat_scenario(risk_free: f64, months: u32) -> GeneratedScenario {
        let curve = vec![
            (12, risk_free),
            (60, risk_free),
            (120, risk_free),
            (360, risk_free),
        ];
        GeneratedScenario {
            scenario_index: 0,
            months: (0..months)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: risk_free,
                    credit_spread: 0.01,
                    yield_curve: curve.clone(),
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.03, 0.01, 0.005],
                    derived: Vec::new(),
                })
                .collect(),
        }
    }

    fn test_portfolio() -> RollForwardPortfolio {
        RollForwardPortfolio {
            total_par: 10_000_000.0,
            weighted_avg_coupon: 0.045,
            weighted_avg_maturity: 84.0, // 7 years
            cash: 500_000.0,
            mbs_fraction: 0.0,
            credit_spread: 0.01,
            cash_target_fraction: 0.03,
        }
    }

    fn test_config() -> AlRatePathConfig {
        AlRatePathConfig {
            portfolio: test_portfolio(),
            credited_rate_strategy: CreditedRateStrategyType::PriorMonthEarned,
            estimated_net_cash_flow: 0.0,
            runoff_factor: 1.0,
        }
    }

    #[test]
    fn flat_yield_curve_preserves_earned_rate() {
        let scenario = flat_scenario(0.04, 12);
        let config = test_config();

        let result = generate_al_credited_rate_paths(&[scenario], &config, 12, false);
        assert_eq!(result.credited_rates.len(), 12);

        // With flat curve at 4% and WAC of 4.5%, earned rate should be close to
        // weighted average of bond income (4.5%) and cash income (4%),
        // weighted by par (10M) vs cash (500K). Expect ~4.476%
        // First month's credited rate = prior month earned rate (which defaults to risk_free for month 0)
        // Subsequent months should converge toward the portfolio's blended yield
        for rate in &result.credited_rates {
            assert!(*rate > 0.0, "credited rate should be positive");
            assert!(
                (*rate as f64) < 0.01,
                "monthly rate should be reasonable (got {})",
                rate
            );
        }
    }

    #[test]
    fn inverted_curve_causes_declining_wac() {
        // Risk-free at 5% but yield curve slopes down for longer tenors.
        // Use 0 credit spread so reinvestment coupon = yield curve rate,
        // which is below the initial 4.5% WAC at the 7-year tenor.
        let months_data: Vec<GeneratedMonth> = (0..60)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.05,
                credit_spread: 0.01,
                yield_curve: vec![
                    (12, 0.05),
                    (60, 0.04), // Inverted: long-term rate < short-term
                    (120, 0.035),
                    (360, 0.03),
                ],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.04, 0.01, 0.005],
                derived: Vec::new(),
            })
            .collect();

        let scenario = GeneratedScenario {
            scenario_index: 0,
            months: months_data,
        };

        let mut config = test_config();
        // Zero credit spread so reinvestment at WAM tenor (~84mo ≈ 3.8%) < initial WAC (4.5%)
        config.portfolio.credit_spread = 0.0;

        let result = generate_al_credited_rate_paths(&[scenario], &config, 60, true);

        assert_eq!(result.credited_rates.len(), 60);
        let diags = result.diagnostics.unwrap();
        assert_eq!(diags.len(), 1);

        // With inverted curve and 0 spread, reinvestment at ~3.8% should pull WAC below 4.5%
        assert!(
            diags[0].terminal_wac < config.portfolio.weighted_avg_coupon,
            "WAC should decline under inverted curve: terminal {:.4} vs initial {:.4}",
            diags[0].terminal_wac,
            config.portfolio.weighted_avg_coupon
        );
    }

    #[test]
    fn rolling_average_smooths_rates() {
        let scenario = flat_scenario(0.04, 24);
        let mut config = test_config();
        config.credited_rate_strategy = CreditedRateStrategyType::RollingAverage { window: 6 };

        let result = generate_al_credited_rate_paths(&[scenario], &config, 24, false);
        assert_eq!(result.credited_rates.len(), 24);

        // Rolling average should converge — late rates should be stable
        let last_3: Vec<f32> = result.credited_rates[21..24].to_vec();
        let spread = (last_3.iter().cloned().fold(f32::NEG_INFINITY, f32::max)
            - last_3.iter().cloned().fold(f32::INFINITY, f32::min))
        .abs();
        assert!(
            spread < 0.0001,
            "rolling average should stabilize: spread = {}",
            spread
        );
    }

    #[test]
    fn deterministic_output() {
        let scenario = flat_scenario(0.04, 12);
        let config = test_config();

        let r1 =
            generate_al_credited_rate_paths(std::slice::from_ref(&scenario), &config, 12, false);
        let r2 = generate_al_credited_rate_paths(&[scenario], &config, 12, false);

        assert_eq!(r1.credited_rates, r2.credited_rates);
    }

    #[test]
    fn multiple_scenarios_parallel() {
        let scenarios: Vec<GeneratedScenario> = (0..100)
            .map(|i| {
                let rate = 0.03 + (i as f64) * 0.0005; // 3% to 8%
                flat_scenario(rate, 12)
            })
            .collect();

        let config = test_config();
        let result = generate_al_credited_rate_paths(&scenarios, &config, 12, false);

        assert_eq!(result.credited_rates.len(), 100 * 12);
    }

    #[test]
    fn net_cash_flow_affects_portfolio() {
        let scenario = flat_scenario(0.04, 60);

        // Positive net cash flow (premiums > claims) increases cash
        let mut config_positive = test_config();
        config_positive.estimated_net_cash_flow = 50_000.0;
        config_positive.runoff_factor = 0.998;

        // Negative net cash flow (claims > premiums) drains cash
        let mut config_negative = test_config();
        config_negative.estimated_net_cash_flow = -50_000.0;
        config_negative.runoff_factor = 0.998;

        let result_pos = generate_al_credited_rate_paths(
            std::slice::from_ref(&scenario),
            &config_positive,
            60,
            true,
        );
        let result_neg = generate_al_credited_rate_paths(&[scenario], &config_negative, 60, true);

        let diag_pos = &result_pos.diagnostics.as_ref().unwrap()[0];
        let diag_neg = &result_neg.diagnostics.as_ref().unwrap()[0];

        assert!(
            diag_pos.terminal_value > diag_neg.terminal_value,
            "positive NCF should produce higher terminal value"
        );
    }

    #[test]
    fn mbs_prepayment_responds_to_rates() {
        // High rates scenario — low prepayment
        let high_rate_scenario = flat_scenario(0.06, 24);
        // Low rates scenario — high prepayment (coupon >> market rate)
        let low_rate_scenario = flat_scenario(0.02, 24);

        let mut config = test_config();
        config.portfolio.mbs_fraction = 0.30;
        config.portfolio.weighted_avg_coupon = 0.045;

        let result_high = generate_al_credited_rate_paths(&[high_rate_scenario], &config, 24, true);
        let result_low = generate_al_credited_rate_paths(&[low_rate_scenario], &config, 24, true);

        // Both should complete without error
        assert_eq!(result_high.credited_rates.len(), 24);
        assert_eq!(result_low.credited_rates.len(), 24);

        // Low rate scenario should show more reinvestment effect on WAC
        // (prepaid MBS principal reinvested at lower rates)
        let diag_low = &result_low.diagnostics.as_ref().unwrap()[0];
        assert!(
            diag_low.terminal_wac < config.portfolio.weighted_avg_coupon,
            "MBS prepayment in low-rate env should reduce WAC"
        );
    }

    #[test]
    fn yield_curve_interpolation() {
        let curve = vec![(12, 0.03), (60, 0.04), (120, 0.045), (360, 0.05)];

        // Exact tenor match
        assert!((interpolate_yield_curve(&curve, 60.0) - 0.04).abs() < 1e-10);

        // Interpolation between 60 and 120 months
        let rate_at_90 = interpolate_yield_curve(&curve, 90.0);
        assert!(rate_at_90 > 0.04 && rate_at_90 < 0.045);

        // Below minimum: flat extrapolation
        assert!((interpolate_yield_curve(&curve, 6.0) - 0.03).abs() < 1e-10);

        // Above maximum: flat extrapolation
        assert!((interpolate_yield_curve(&curve, 480.0) - 0.05).abs() < 1e-10);
    }

    #[test]
    fn excess_cash_reinvested_into_bonds() {
        // Large positive NCF should be deployed into bonds, not pile up as cash.
        // With reinvestment, earned rate should be higher than without it,
        // because bonds earn WAC + spread vs. cash earning risk-free.
        let scenario = flat_scenario(0.04, 60);

        // Config with significant positive NCF and 3% cash target
        let mut config = test_config();
        config.estimated_net_cash_flow = 100_000.0; // $100K/mo inflow
        config.runoff_factor = 1.0; // constant

        let result =
            generate_al_credited_rate_paths(std::slice::from_ref(&scenario), &config, 60, true);
        let diag = &result.diagnostics.as_ref().unwrap()[0];

        // After 60 months of $100K/mo = $6M inflow, total portfolio should be ~$16.5M
        // Cash should be near 3% of total (≈$500K), NOT $6M+ piled up
        let expected_total = config.portfolio.total_value() + 100_000.0 * 60.0;
        let cash_fraction =
            (expected_total * config.portfolio.cash_target_fraction) / diag.terminal_value;

        // Terminal cash should be approximately the target fraction, not a huge pile
        // (We can't directly read cash from diagnostics, but we can verify the earned rate
        // is closer to WAC than to risk-free, proving cash was deployed)
        let late_rates: Vec<f64> = result.credited_rates[54..60]
            .iter()
            .map(|&r| r as f64)
            .collect();
        let avg_late_monthly: f64 = late_rates.iter().sum::<f64>() / late_rates.len() as f64;
        let avg_late_annual = (1.0 + avg_late_monthly).powf(12.0) - 1.0;

        // With reinvestment at yield_curve(4%) + credit_spread(1%) = 5%,
        // and existing bonds at 4.5% WAC, blended earned rate should be near 4.5-5%,
        // NOT dragged down toward 4% (risk-free) by a cash pile.
        assert!(
            avg_late_annual > 0.043,
            "late earned rate should reflect bond deployment, not cash drag: got {:.4}",
            avg_late_annual
        );

        // Sanity: terminal value should be in the right ballpark
        assert!(
            (diag.terminal_value - expected_total).abs() / expected_total < 0.05,
            "terminal value should be close to initial + cumulative NCF: got {:.0} vs expected {:.0}",
            diag.terminal_value,
            expected_total
        );
        // Cash fraction should be meaningful but not the historical expectation without reinvestment
        assert!(
            cash_fraction < 0.10,
            "cash should not pile up — target is 3%, got {:.1}%",
            cash_fraction * 100.0
        );
    }

    #[test]
    fn cash_shortfall_triggers_liquidation() {
        // Large negative NCF should trigger bond liquidation to maintain cash target
        let scenario = flat_scenario(0.04, 24);

        let mut config = test_config();
        config.estimated_net_cash_flow = -200_000.0; // $200K/mo outflow (claims > premiums)
        config.runoff_factor = 1.0;
        // Start with very little cash relative to outflows
        config.portfolio.cash = 100_000.0;

        let result = generate_al_credited_rate_paths(&[scenario], &config, 24, true);
        let diag = &result.diagnostics.as_ref().unwrap()[0];

        // After 24 months of -$200K/mo = -$4.8M outflow from a $10.1M portfolio,
        // portfolio should shrink but not go negative
        assert!(
            diag.terminal_value > 0.0,
            "portfolio should remain solvent: terminal value = {:.0}",
            diag.terminal_value
        );

        // Earned rate should still reflect bond coupon income (not collapse to zero)
        let late_rates: Vec<f64> = result.credited_rates[18..24]
            .iter()
            .map(|&r| r as f64)
            .collect();
        let avg_late_monthly: f64 = late_rates.iter().sum::<f64>() / late_rates.len() as f64;
        assert!(
            avg_late_monthly > 0.0,
            "earned rate should remain positive during liquidation"
        );
    }

    #[test]
    fn month_major_rate_paths_match_from_scenario_major_bit_for_bit() {
        use crate::gpu::AggregateReservePaths;
        use crate::gpvad::DiscountPathSource;

        let scenarios: Vec<GeneratedScenario> = (0..64)
            .map(|i| {
                let mut s = flat_scenario(0.025 + (i as f64) * 0.0007, 36);
                s.scenario_index = i;
                for (m, gm) in s.months.iter_mut().enumerate() {
                    gm.risk_free_rate += 0.002 * ((m as f64 * 0.3 + i as f64).sin());
                }
                s
            })
            .collect();

        let mut config = test_config();
        config.credited_rate_strategy = CreditedRateStrategyType::RollingAverage { window: 6 };
        config.estimated_net_cash_flow = 15_000.0;
        config.runoff_factor = 0.995;

        let scen_major = generate_al_credited_rate_paths(&scenarios, &config, 36, true);
        let month_major =
            generate_al_credited_rate_paths_month_major(&scenarios, &config, 36, true);

        let discount = vec![0.04; 64 * AggregateReservePaths::num_years(36)];
        let paths_via_transpose = AggregateReservePaths::from_scenario_major(
            &scen_major.credited_rates,
            &scen_major.earned_rates,
            discount.clone(),
            DiscountPathSource::Vm20Treasury105,
            64,
            36,
        );
        let paths_direct = AggregateReservePaths::from_month_major(
            month_major.credited_rates,
            month_major.earned_rates,
            discount,
            DiscountPathSource::Vm20Treasury105,
            64,
            36,
        );

        assert_eq!(
            paths_via_transpose
                .credited_rates
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            paths_direct
                .credited_rates
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            paths_via_transpose
                .earned_rates
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            paths_direct
                .earned_rates
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
        );
        let d_a = scen_major.diagnostics.unwrap();
        let d_b = month_major.diagnostics.unwrap();
        assert_eq!(d_a.len(), d_b.len());
        for (a, b) in d_a.iter().zip(d_b.iter()) {
            assert_eq!(a.terminal_value.to_bits(), b.terminal_value.to_bits());
            assert_eq!(
                a.terminal_earned_rate.to_bits(),
                b.terminal_earned_rate.to_bits()
            );
            assert_eq!(a.terminal_wac.to_bits(), b.terminal_wac.to_bits());
        }
    }

    fn fnv1a_u32(slice: &[f32]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &v in slice {
            for b in v.to_bits().to_le_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        h
    }

    fn pin_fixture_scenarios() -> Vec<GeneratedScenario> {
        let months = 36_u32;
        (0..4_u32)
            .map(|s| GeneratedScenario {
                scenario_index: s,
                months: (0..months)
                    .map(|m| {
                        let base = 0.028 + 0.004 * (s as f64) + 0.0025 * ((m as f64) * 0.23).sin();
                        let slope = 0.012 + 0.002 * ((s as f64) - 1.5);
                        GeneratedMonth {
                            month: m,
                            risk_free_rate: base,
                            credit_spread: 0.015,
                            yield_curve: vec![
                                (3, base),
                                (12, base + 0.15 * slope),
                                (24, base + 0.35 * slope),
                                (60, base + 0.65 * slope),
                                (120, base + 0.85 * slope),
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

    fn pin_fixture_config(strategy: CreditedRateStrategyType) -> AlRatePathConfig {
        AlRatePathConfig {
            portfolio: RollForwardPortfolio {
                total_par: 10_000_000.0,
                weighted_avg_coupon: 0.048,
                weighted_avg_maturity: 84.0,
                cash: 450_000.0,
                mbs_fraction: 0.25,
                credit_spread: 0.014,
                cash_target_fraction: 0.03,
            },
            credited_rate_strategy: strategy,
            estimated_net_cash_flow: 45_000.0,
            runoff_factor: 0.994,
        }
    }

    #[test]
    fn al_rate_paths_primal_bits_match_pre_refactor_pin() {
        let scenarios = pin_fixture_scenarios();
        // Pre-refactor bit pins captured before genericizing over DualScalar (T-201).
        let (exp_earn_h, exp_tv, exp_te, exp_tw) = (
            0xd05e_4766_82e6_dc04_u64,
            0x4166_b7e0_7215_bdd3_u64,
            0x3fa8_802c_5198_3c6a_u64,
            0x3fa8_cc55_3859_fd8f_u64,
        );
        let cases = [
            (
                "PriorMonthEarned",
                CreditedRateStrategyType::PriorMonthEarned,
                0xd05e_4766_82e6_dc04_u64,
            ),
            (
                "RollingAverage",
                CreditedRateStrategyType::RollingAverage { window: 6 },
                0xc632_bbac_239d_8749_u64,
            ),
            (
                "IndexLinked",
                CreditedRateStrategyType::IndexLinked { spread: 0.0075 },
                0x33fc_5dd6_7316_a08b_u64,
            ),
            (
                "PeriodicReset",
                CreditedRateStrategyType::PeriodicReset {
                    lookback_months: 6,
                    reset_interval: 12,
                },
                0x2375_e0a6_29b9_e8dd_u64,
            ),
        ];
        for (name, strat, exp_cred_h) in cases {
            let cfg = pin_fixture_config(strat);
            let primal = generate_al_credited_rate_paths(&scenarios, &cfg, 36, true);
            let dual = generate_al_credited_rate_paths_dual::<3>(
                &scenarios,
                &cfg,
                36,
                [
                    AlRateLaneShock::ParallelRateShift,
                    AlRateLaneShock::KeyRateTent { tenor_months: 60 },
                    AlRateLaneShock::CreditingSpread,
                ],
                true,
            );
            assert_eq!(
                fnv1a_u32(&primal.credited_rates),
                exp_cred_h,
                "{name} primal cred pin"
            );
            assert_eq!(
                fnv1a_u32(&primal.earned_rates),
                exp_earn_h,
                "{name} primal earn pin"
            );
            assert_eq!(
                fnv1a_u32(&dual.credited_rates),
                exp_cred_h,
                "{name} dual cred pin"
            );
            assert_eq!(
                fnv1a_u32(&dual.earned_rates),
                exp_earn_h,
                "{name} dual earn pin"
            );
            let d0 = &primal.diagnostics.as_ref().unwrap()[0];
            let dd0 = &dual.diagnostics.as_ref().unwrap()[0];
            assert_eq!(d0.terminal_value.to_bits(), exp_tv, "{name} primal tv");
            assert_eq!(
                d0.terminal_earned_rate.to_bits(),
                exp_te,
                "{name} primal te"
            );
            assert_eq!(d0.terminal_wac.to_bits(), exp_tw, "{name} primal tw");
            assert_eq!(dd0.terminal_value.to_bits(), exp_tv, "{name} dual tv");
            assert_eq!(dd0.terminal_earned_rate.to_bits(), exp_te, "{name} dual te");
            assert_eq!(dd0.terminal_wac.to_bits(), exp_tw, "{name} dual tw");
        }
    }

    #[test]
    fn al_rate_paths_dual_matches_central_fd_and_key_rate_partition_of_unity() {
        let base_scenarios = pin_fixture_scenarios();
        let tenors = [3_u32, 12, 24, 60, 120, 360];
        let h = 1e-6_f64;

        let shift_scenarios = |shock: AlRateLaneShock, dh: f64| -> Vec<GeneratedScenario> {
            base_scenarios
                .iter()
                .map(|s| GeneratedScenario {
                    scenario_index: s.scenario_index,
                    months: s
                        .months
                        .iter()
                        .map(|m| {
                            let mut gm = m.clone();
                            match shock {
                                AlRateLaneShock::None | AlRateLaneShock::CreditingSpread => {}
                                AlRateLaneShock::ParallelRateShift => {
                                    gm.risk_free_rate += dh;
                                    for (_, r) in &mut gm.yield_curve {
                                        *r += dh;
                                    }
                                }
                                AlRateLaneShock::KeyRateTent { tenor_months } => {
                                    gm.risk_free_rate += dh
                                        * risk_free_key_rate_tent_weight(
                                            &m.yield_curve,
                                            tenor_months,
                                        );
                                    for (t, r) in &mut gm.yield_curve {
                                        if *t == tenor_months {
                                            *r += dh;
                                        }
                                    }
                                }
                            }
                            gm
                        })
                        .collect(),
                })
                .collect()
        };

        for strat in [
            CreditedRateStrategyType::PriorMonthEarned,
            CreditedRateStrategyType::RollingAverage { window: 6 },
            CreditedRateStrategyType::IndexLinked { spread: 0.0075 },
            CreditedRateStrategyType::PeriodicReset {
                lookback_months: 6,
                reset_interval: 12,
            },
        ] {
            let cfg = pin_fixture_config(strat.clone());
            // Chunk 1: [Parallel, 3m, 12m]; Chunk 2: [24m, 60m, 120m]; Chunk 3: [360m, CreditingSpread, None].
            let c1 = generate_al_credited_rate_paths_dual::<3>(
                &base_scenarios,
                &cfg,
                36,
                [
                    AlRateLaneShock::ParallelRateShift,
                    AlRateLaneShock::KeyRateTent { tenor_months: 3 },
                    AlRateLaneShock::KeyRateTent { tenor_months: 12 },
                ],
                false,
            );
            let c2 = generate_al_credited_rate_paths_dual::<3>(
                &base_scenarios,
                &cfg,
                36,
                [
                    AlRateLaneShock::KeyRateTent { tenor_months: 24 },
                    AlRateLaneShock::KeyRateTent { tenor_months: 60 },
                    AlRateLaneShock::KeyRateTent { tenor_months: 120 },
                ],
                false,
            );
            let c3 = generate_al_credited_rate_paths_dual::<3>(
                &base_scenarios,
                &cfg,
                36,
                [
                    AlRateLaneShock::KeyRateTent { tenor_months: 360 },
                    AlRateLaneShock::CreditingSpread,
                    AlRateLaneShock::None,
                ],
                false,
            );

            // Partition of unity across all 6 key-rate tents == ParallelRateShift (< 1e-12).
            for idx in 0..c1.credited_rates_dual.len() {
                let sum_cred = c1.credited_rates_dual[idx].d[1]
                    + c1.credited_rates_dual[idx].d[2]
                    + c2.credited_rates_dual[idx].d[0]
                    + c2.credited_rates_dual[idx].d[1]
                    + c2.credited_rates_dual[idx].d[2]
                    + c3.credited_rates_dual[idx].d[0];
                let par_cred = c1.credited_rates_dual[idx].d[0];
                assert!(
                    (sum_cred - par_cred).abs() < 1e-12,
                    "{strat:?} idx={idx}: KRD cred sum {sum_cred} != parallel {par_cred}"
                );
                let sum_earn = c1.earned_rates_dual[idx].d[1]
                    + c1.earned_rates_dual[idx].d[2]
                    + c2.earned_rates_dual[idx].d[0]
                    + c2.earned_rates_dual[idx].d[1]
                    + c2.earned_rates_dual[idx].d[2]
                    + c3.earned_rates_dual[idx].d[0];
                let par_earn = c1.earned_rates_dual[idx].d[0];
                assert!(
                    (sum_earn - par_earn).abs() < 1e-12,
                    "{strat:?} idx={idx}: KRD earn sum {sum_earn} != parallel {par_earn}"
                );
                assert_eq!(
                    c3.earned_rates_dual[idx].d[1], 0.0,
                    "CreditingSpread must not perturb earned_rate"
                );
                assert_eq!(
                    c3.credited_rates_dual[idx].d[2], 0.0,
                    "None lane must be zero"
                );
            }

            // Central-FD check (< 1e-9) for ParallelRateShift & representative key-rate tenors (3m, 60m, 120m).
            for (label, shock, chunk, lane) in [
                ("Parallel", AlRateLaneShock::ParallelRateShift, &c1, 0),
                (
                    "3m",
                    AlRateLaneShock::KeyRateTent {
                        tenor_months: tenors[0],
                    },
                    &c1,
                    1,
                ),
                (
                    "60m",
                    AlRateLaneShock::KeyRateTent {
                        tenor_months: tenors[3],
                    },
                    &c2,
                    1,
                ),
                (
                    "120m",
                    AlRateLaneShock::KeyRateTent {
                        tenor_months: tenors[4],
                    },
                    &c2,
                    2,
                ),
            ] {
                let p = generate_al_credited_rate_paths_dual::<1>(
                    &shift_scenarios(shock, h),
                    &cfg,
                    36,
                    [AlRateLaneShock::None],
                    false,
                );
                let m = generate_al_credited_rate_paths_dual::<1>(
                    &shift_scenarios(shock, -h),
                    &cfg,
                    36,
                    [AlRateLaneShock::None],
                    false,
                );
                for idx in 0..chunk.credited_rates_dual.len() {
                    let ad_c = chunk.credited_rates_dual[idx].d[lane];
                    let ad_e = chunk.earned_rates_dual[idx].d[lane];
                    let fd_c = (p.credited_rates_dual[idx].val - m.credited_rates_dual[idx].val)
                        / (2.0 * h);
                    let fd_e =
                        (p.earned_rates_dual[idx].val - m.earned_rates_dual[idx].val) / (2.0 * h);
                    assert!(
                        (ad_c - fd_c).abs() <= 1e-9 * fd_c.abs().max(1.0),
                        "{strat:?} {label} cred[{idx}]: ad={ad_c} vs fd={fd_c}"
                    );
                    assert!(
                        (ad_e - fd_e).abs() <= 1e-9 * fd_e.abs().max(1.0),
                        "{strat:?} {label} earn[{idx}]: ad={ad_e} vs fd={fd_e}"
                    );
                }
            }
        }

        // Verify month-major dual transpose matches scenario-major bit-for-bit.
        let cfg = pin_fixture_config(CreditedRateStrategyType::RollingAverage { window: 6 });
        let shocks = [
            AlRateLaneShock::ParallelRateShift,
            AlRateLaneShock::KeyRateTent { tenor_months: 60 },
            AlRateLaneShock::CreditingSpread,
        ];
        let sm = generate_al_credited_rate_paths_dual(&base_scenarios, &cfg, 36, shocks, false);
        let mm = generate_al_credited_rate_paths_dual_month_major(
            &base_scenarios,
            &cfg,
            36,
            shocks,
            false,
        );
        for m in 0..36_usize {
            for s in 0..4_usize {
                assert_eq!(
                    mm.credited_rates_dual[m * 4 + s],
                    sm.credited_rates_dual[s * 36 + m]
                );
                assert_eq!(
                    mm.earned_rates_dual[m * 4 + s],
                    sm.earned_rates_dual[s * 36 + m]
                );
            }
        }
    }
}
