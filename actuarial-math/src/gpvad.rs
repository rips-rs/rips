//! **aggregate-gpvad-reserve PR-1** — the host-side stochastic reserve
//! statistic: per-scenario **greatest present value of accumulated
//! deficiency** (GPVAD) on a block's aggregate net cash flow, and the
//! aggregate CTE over scenarios. Pure math: no device, no engine, no
//! scenario type (spec `design.md` §1).
//!
//! Authority is the 2026 Valuation Manual. The per-scenario reserve is
//! VM-20 §5.B (starting assets plus the maximum over evaluation points of the
//! discounted negative projected statement value of assets) and VM-21 §4.B
//! (starting assets less allocated PIMR plus GPVAD, floored at aggregate cash
//! surrender value). Two points where the VM overrides the spec's first
//! sketch, and which this module follows:
//!
//! - **The deficiency is signed, not floored per point.** VM-20 §5.B.1's
//!   guidance note: "the projected statement value … may be negative or
//!   positive"; VM-21 §4.B's: "the greatest present value of accumulated
//!   deficiencies can be negative." An over-funded scenario therefore
//!   reserves *below* its starting assets. Under VM-20 the model start date is
//!   itself an evaluation point, whose value is `−A0`, so the scenario
//!   reserve is bounded at zero from below.
//! - **The discount path is prescribed, not the scenario's own earned rate**
//!   (VM-20 §7.H.4: one-year Treasury at the beginning of each projection
//!   year × 1.05; VM-21/22 §4.B.3: NAER on the additional invested assets),
//!   and it is an input here (REQ-103). The earned rate rolls assets forward;
//!   the discount path present-values the deficiency; the two are independent.
//!
//! Sign convention (load-bearing, REQ-108): `ncf` is **inflow-positive** —
//! `premium − death_claims − surrender_payouts` — the opposite of the interim
//! shader's outflow-positive net PV. Every site flips together.

use serde::{Deserialize, Serialize};

use crate::ad::{Dual, DualScalar};

/// Which framework's mechanics apply (spec `design.md` §0). The basis selects
/// the evaluation points, the cash-surrender-value floor and where PIMR is
/// subtracted; the discount path is an input either way.
///
/// v1 wires **VM-20** end to end (the engine's stochastic path is UL/VUL —
/// decision D-0). VM-21/22 mechanics are implemented in the pure math so the
/// prescribed differences are visible in the type, but their discount path
/// (NAER on the *additional* assets needed to eliminate the deficiency) is a
/// solve, not a lookup, and is not derived anywhere yet; [`Self::ensure_v1_supported`]
/// is the config-time gate (REQ-001).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegulatoryBasis {
    /// Life products (UL / VUL). VM-20 §5.
    Vm20,
    /// Variable annuities. VM-21 §4.
    Vm21,
    /// Non-variable annuities. VM-22 (VM-21 mechanics).
    Vm22,
}

impl RegulatoryBasis {
    /// Manifest label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vm20 => "vm20",
            Self::Vm21 => "vm21",
            Self::Vm22 => "vm22",
        }
    }

    /// VM-20 §5.B.1 evaluates at the model start date as well as each year
    /// end; VM-21 §4.A.1 at year ends only.
    pub fn evaluates_model_start(self) -> bool {
        matches!(self, Self::Vm20)
    }

    /// VM-21 §4.B: the scenario reserve is not less than the aggregate cash
    /// surrender value at the valuation date. VM-20 has no such floor (its
    /// floor is the NPR, applied to the CTE, not per scenario).
    pub fn applies_csv_floor(self) -> bool {
        !matches!(self, Self::Vm20)
    }

    /// VM-21 §4.B subtracts allocated PIMR inside each scenario reserve;
    /// VM-20 §5.F subtracts it after the CTE.
    pub fn subtracts_pimr_per_scenario(self) -> bool {
        !matches!(self, Self::Vm20)
    }

    /// The config-time gate for the basis wired end to end in v1 (REQ-001):
    /// selecting VM-21/22 fails loudly rather than computing a statistic whose
    /// prescribed discount path nothing derives yet.
    pub fn ensure_v1_supported(self) -> Result<(), String> {
        match self {
            Self::Vm20 => Ok(()),
            other => Err(format!(
                "regulatory basis {other:?} is not wired end to end: its scenario-reserve discount \
                 path is NAER on the additional invested assets (VM-21 §4.B.3), a solve the run \
                 does not perform; use vm20 (decision D-0, spec/aggregate-gpvad-reserve)"
            )),
        }
    }
}

/// Intra-year roll-forward convention (design D-2): whether a month's net
/// cash flow earns that month's interest. Deficiencies are evaluated at year
/// ends regardless; this is the modelling choice within the year, made
/// explicit so it is carried into the manifest rather than being an implicit
/// code convention (REQ-109).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CashFlowTiming {
    /// `A[m] = (A[m−1] + ncf[m]) · (1 + i[m])` — the flow arrives at the start
    /// of the month and earns the month's interest (design §1.3, the default).
    BeginningOfMonth,
    /// `A[m] = A[m−1] · (1 + i[m]) + ncf[m]` — the flow arrives at the end of
    /// the month and earns nothing that month.
    EndOfMonth,
}

impl CashFlowTiming {
    /// Manifest label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BeginningOfMonth => "beginning_of_month",
            Self::EndOfMonth => "end_of_month",
        }
    }
}

/// The block's aggregate net cash flow, `[max_months × num_scenarios]`,
/// month-major (`index = month · num_scenarios + scenario`), inflow-positive.
///
/// Chunks of the block (policy subsets, device readbacks) are folded in with
/// compensated summation per cell (REQ-110): summing *signed* aggregate flows
/// reintroduces at block level the benefit/premium offset that the per-pair
/// path removed, against a much smaller aggregate net. The compensation is
/// Kahan–Babuška (Neumaier): plain Kahan loses its correction term when a
/// chunk's value dominates the running sum — exactly the cancellation case —
/// whereas the Neumaier branch captures the low bits of whichever operand is
/// smaller. Reads return the compensated value.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateCashFlows {
    max_months: usize,
    num_scenarios: usize,
    ncf: Vec<f64>,
    compensation: Vec<f64>,
}

impl AggregateCashFlows {
    /// An all-zero carrier of the given shape.
    pub fn new(max_months: usize, num_scenarios: usize) -> Self {
        let n = max_months * num_scenarios;
        Self {
            max_months,
            num_scenarios,
            ncf: vec![0.0; n],
            compensation: vec![0.0; n],
        }
    }

    /// Construct from pre-populated month-major buffers of length `max_months * num_scenarios`.
    pub(crate) fn from_raw(
        max_months: usize,
        num_scenarios: usize,
        ncf: Vec<f64>,
        compensation: Vec<f64>,
    ) -> Self {
        debug_assert_eq!(ncf.len(), max_months * num_scenarios);
        debug_assert_eq!(compensation.len(), max_months * num_scenarios);
        Self {
            max_months,
            num_scenarios,
            ncf,
            compensation,
        }
    }

    pub fn max_months(&self) -> usize {
        self.max_months
    }

    pub fn num_scenarios(&self) -> usize {
        self.num_scenarios
    }

    /// Cell index for `(month, scenario)`.
    pub fn index(&self, month: usize, scenario: usize) -> usize {
        debug_assert!(month < self.max_months && scenario < self.num_scenarios);
        month * self.num_scenarios + scenario
    }

    /// The compensated cell value.
    pub fn get(&self, month: usize, scenario: usize) -> f64 {
        let i = self.index(month, scenario);
        self.ncf[i] + self.compensation[i]
    }

    /// Add one value into one cell, compensated.
    pub fn add(&mut self, month: usize, scenario: usize, value: f64) {
        let i = self.index(month, scenario);
        neumaier_add(&mut self.ncf[i], &mut self.compensation[i], value);
    }

    /// Fold a chunk of the same shape in, cell by cell, compensated.
    ///
    /// # Panics
    /// If `chunk.len()` is not `max_months · num_scenarios`.
    pub fn accumulate_chunk(&mut self, chunk: &[f64]) {
        assert_eq!(
            chunk.len(),
            self.ncf.len(),
            "chunk shape must match the carrier ({} × {})",
            self.max_months,
            self.num_scenarios
        );
        for ((sum, comp), &v) in self.ncf.iter_mut().zip(&mut self.compensation).zip(chunk) {
            neumaier_add(sum, comp, v);
        }
    }

    /// The month-major matrix, compensated, as an owned vector.
    pub fn to_vec(&self) -> Vec<f64> {
        self.ncf
            .iter()
            .zip(&self.compensation)
            .map(|(s, c)| s + c)
            .collect()
    }

    /// One scenario's monthly series (a strided column of the month-major
    /// matrix), written into `out`.
    pub fn scenario_series(&self, scenario: usize, out: &mut Vec<f64>) {
        out.clear();
        out.extend((0..self.max_months).map(|m| self.get(m, scenario)));
    }
}

/// Kahan–Babuška (Neumaier) compensated `sum += value`: the rounding error of
/// the addition is recovered from whichever operand is the smaller and
/// accumulated separately; the true total is `sum + compensation`.
pub(crate) fn neumaier_add(sum: &mut f64, compensation: &mut f64, value: f64) {
    let t = *sum + value;
    if sum.abs() >= value.abs() {
        *compensation += (*sum - t) + value;
    } else {
        *compensation += (value - t) + *sum;
    }
    *sum = t;
}

/// Everything a scenario reserve needs besides the scenario's cash flow.
#[derive(Debug, Clone, Copy)]
pub struct ScenarioReserveInputs<'a> {
    pub basis: RegulatoryBasis,
    pub timing: CashFlowTiming,
    /// Statement value of the assets held against the segment at the
    /// valuation date. Enters the reserve directly (VM-20 §5.B.3), not only as
    /// the roll-forward's opening balance.
    pub starting_assets: f64,
    /// Allocated PIMR balance. Subtracted per scenario under VM-21/22
    /// (§4.B); under VM-20 it is a post-CTE adjustment and ignored here.
    pub allocated_pimr: f64,
    /// Aggregate cash surrender value at the valuation date — the VM-21/22
    /// per-scenario floor. Ignored under VM-20.
    pub cash_surrender_value: f64,
    /// Net earned rate per projection month (monthly effective), the rate
    /// assets roll forward at. Shorter than the cash flow ⇒ the last rate is
    /// held.
    pub earned_rate_monthly: &'a [f64],
    /// Prescribed discount rate per projection **year** (annual effective) —
    /// VM-20 §7.H.4 / VM-21 §4.B.3 — used only to present-value the
    /// deficiency at each evaluation point. Independent of the earned rate
    /// (REQ-103). Shorter than the horizon ⇒ the last rate is held.
    pub discount_rate_annual: &'a [f64],
}

/// One evaluation point of the deficiency series.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EvaluationPoint {
    /// Projection month the point sits at the end of; `0` is the model start
    /// date (VM-20 only), `12·y` the end of projection year `y`.
    pub month: usize,
    /// Present value of the accumulated deficiency at that point: signed,
    /// positive when assets have gone negative.
    pub pv_deficiency: f64,
}

/// The scenario reserve and how it arose.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScenarioReserve {
    pub starting_assets: f64,
    /// Greatest present value of accumulated deficiency over the evaluation
    /// points — signed (VM-21 §4.B guidance note).
    pub gpvad: f64,
    /// The evaluation point that produced `gpvad`.
    pub binding_point: EvaluationPoint,
    /// `starting_assets + gpvad`, less PIMR and floored at CSV where the
    /// basis says so.
    pub reserve: f64,
    /// The VM-21/22 cash-surrender-value floor bound.
    pub floored_at_csv: bool,
}

/// Generic version of [`ScenarioReserveInputs`] parameterized over `S: DualScalar`
/// (`spec/ad-chunking-and-ul-greeks` REQ-201).
#[derive(Debug, Clone, Copy)]
pub struct ScenarioReserveInputsGeneric<'a, S: DualScalar> {
    pub basis: RegulatoryBasis,
    pub timing: CashFlowTiming,
    pub starting_assets: S,
    pub allocated_pimr: S,
    pub cash_surrender_value: S,
    pub earned_rate_monthly: &'a [S],
    pub discount_rate_annual: &'a [S],
}

/// Generic version of [`EvaluationPoint`] parameterized over `S: DualScalar`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EvaluationPointGeneric<S: DualScalar> {
    pub month: usize,
    pub pv_deficiency: S,
}

/// Generic version of [`ScenarioReserve`] parameterized over `S: DualScalar`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScenarioReserveGeneric<S: DualScalar> {
    pub starting_assets: S,
    pub gpvad: S,
    pub binding_point: EvaluationPointGeneric<S>,
    pub reserve: S,
    pub floored_at_csv: bool,
    /// `true` when two distinct evaluation points sit within `1e-12` relative of the
    /// maximum deficiency (non-smooth Danskin tie).
    pub binding_tie: bool,
}

/// `DualScalar`-generic per-scenario GPVAD reserve (`spec/ad-chunking-and-ul-greeks` REQ-201).
///
/// Exact arithmetic order matches the original `f64` implementation so `S = f64`
/// and `S = Dual<f64, N>::val` are 0-ULP bit-identical to pre-refactor primal reserves.
pub fn gpvad_scenario_reserve_generic<S: DualScalar>(
    ncf: &[S],
    inputs: &ScenarioReserveInputsGeneric<'_, S>,
) -> ScenarioReserveGeneric<S> {
    let rate_at = |m: usize| -> S {
        let r = inputs.earned_rate_monthly;
        if r.is_empty() {
            S::zero()
        } else {
            r[m.min(r.len() - 1)]
        }
    };
    let discount_at_year = |y: usize| -> S {
        let d = inputs.discount_rate_annual;
        if d.is_empty() {
            S::zero()
        } else {
            d[y.min(d.len() - 1)]
        }
    };

    let mut best = EvaluationPointGeneric {
        month: 0,
        pv_deficiency: S::from_f64(f64::NEG_INFINITY),
    };
    let mut binding_tie = false;
    let mut consider = |month: usize, pv: S| {
        let pv_p = pv.primal();
        let best_p = best.pv_deficiency.primal();
        if pv_p.is_nan() {
            if !best_p.is_nan() {
                best = EvaluationPointGeneric {
                    month,
                    pv_deficiency: S::from_f64(f64::NAN),
                };
            }
        } else if !best_p.is_nan() {
            if pv_p > best_p {
                binding_tie =
                    best_p.is_finite() && (pv_p - best_p).abs() <= 1e-12 * pv_p.abs().max(1.0);
                best = EvaluationPointGeneric {
                    month,
                    pv_deficiency: pv,
                };
            } else if best_p.is_finite()
                && month != best.month
                && (best_p - pv_p).abs() <= 1e-12 * best_p.abs().max(1.0)
            {
                binding_tie = true;
            }
        }
    };

    if inputs.basis.evaluates_model_start() {
        consider(0, -inputs.starting_assets);
    }

    let mut assets = inputs.starting_assets;
    let mut discount_factor = S::one();
    for (m, &flow) in ncf.iter().enumerate() {
        let growth = S::one() + rate_at(m);
        assets = match inputs.timing {
            CashFlowTiming::BeginningOfMonth => (assets + flow) * growth,
            CashFlowTiming::EndOfMonth => assets * growth + flow,
        };
        if (m + 1) % 12 == 0 {
            let year = (m + 1) / 12;
            discount_factor /= S::one() + discount_at_year(year - 1);
            consider(m + 1, -assets * discount_factor);
        }
    }

    if best.pv_deficiency.primal() == f64::NEG_INFINITY {
        best = EvaluationPointGeneric {
            month: 0,
            pv_deficiency: S::zero(),
        };
    }

    let mut reserve = inputs.starting_assets + best.pv_deficiency;
    if inputs.basis.subtracts_pimr_per_scenario() {
        reserve -= inputs.allocated_pimr;
    }
    let floored_at_csv = if inputs.basis.applies_csv_floor() {
        let csv_p = inputs.cash_surrender_value.primal();
        if csv_p.is_nan() {
            reserve = S::from_f64(f64::NAN);
            false
        } else if !reserve.primal().is_nan() && reserve.primal() < csv_p {
            reserve = inputs.cash_surrender_value;
            true
        } else {
            false
        }
    } else {
        false
    };

    ScenarioReserveGeneric {
        starting_assets: inputs.starting_assets,
        gpvad: best.pv_deficiency,
        binding_point: best,
        reserve,
        floored_at_csv,
        binding_tie,
    }
}

/// The per-scenario reserve (design §1.3, as corrected by the VM).
///
/// Assets open at `starting_assets` and roll forward monthly against the
/// scenario's aggregate net cash flow at the earned rate, under `timing`.
/// At each evaluation point — every projection year end, plus the model start
/// date under VM-20 — the negative of the asset balance is present-valued at
/// the prescribed annual discount path compounded from the projection start.
/// The reserve is `starting_assets` plus the greatest of those values.
///
/// A horizon that is not a whole number of years has no evaluation point in
/// its trailing months; the VM evaluates at year ends and the projection
/// period is expected to be whole years.
pub fn gpvad_scenario_reserve(ncf: &[f64], inputs: &ScenarioReserveInputs<'_>) -> ScenarioReserve {
    let g = gpvad_scenario_reserve_generic::<f64>(
        ncf,
        &ScenarioReserveInputsGeneric {
            basis: inputs.basis,
            timing: inputs.timing,
            starting_assets: inputs.starting_assets,
            allocated_pimr: inputs.allocated_pimr,
            cash_surrender_value: inputs.cash_surrender_value,
            earned_rate_monthly: inputs.earned_rate_monthly,
            discount_rate_annual: inputs.discount_rate_annual,
        },
    );
    ScenarioReserve {
        starting_assets: g.starting_assets,
        gpvad: g.gpvad,
        binding_point: EvaluationPoint {
            month: g.binding_point.month,
            pv_deficiency: g.binding_point.pv_deficiency,
        },
        reserve: g.reserve,
        floored_at_csv: g.floored_at_csv,
    }
}

/// The aggregate CTE over scenario reserves (design §1.4, REQ-106).
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateCteResult {
    /// Mean of the worst `(1 − cte_level)` fraction; `0` for no scenarios.
    pub cte: f64,
    /// Every scenario as `(scenario index, reserve)`, ranked ascending.
    pub ranked: Vec<(usize, f64)>,
    /// Position in `ranked` where the tail starts: `floor(n · cte_level)`.
    pub tail_start: usize,
    /// The biting scenarios — the indices of `ranked[tail_start..]`.
    pub tail_indices: Vec<usize>,
}

/// Strict weak ordering over `f64` that places all `NaN` values (regardless of
/// sign bit) strictly above all finite and infinite values, so ascending tail
/// slices never silently drop a `-NaN` produced by arithmetic (e.g. `0.0 / 0.0`).
#[inline]
fn cmp_f64_nan_high(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => a.total_cmp(&b),
    }
}

/// Canonical NAIC / VM-20 discrete CTE upper-tail start index on `n`
/// ascending-sorted scenario values at `cte_level`.
///
/// Returns `0` when `n == 0` and `n` when `cte_level` is non-finite; otherwise
/// selects the unique index `tail_start` in `0..n` satisfying
/// `tail_start / n <= cte_level < (tail_start + 1) / n` (clamped to `0..n`,
/// matching `worst_n = ceil((1 - cte_level) * n)` without floating-point
/// boundary drift).
#[inline]
pub fn discrete_cte_tail_start(n: usize, cte_level: f64) -> usize {
    if n == 0 {
        return 0;
    }
    if !cte_level.is_finite() {
        return n;
    }
    crate::optimal_transport::equal_weight_upper_tail_start(n, cte_level)
}

/// Canonical NAIC / VM-20 discrete CTE computed directly on an already
/// ascending-sorted slice of samples (e.g. `MonthStats` summaries without
/// re-sorting). Returns `0.0` on an empty slice and `f64::NAN` on a non-finite
/// `cte_level`.
#[inline]
pub fn discrete_cte_from_sorted_ascending(sorted_asc: &[f64], cte_level: f64) -> f64 {
    let n = sorted_asc.len();
    if n == 0 {
        return 0.0;
    }
    if !cte_level.is_finite() {
        return f64::NAN;
    }
    let tail_start = discrete_cte_tail_start(n, cte_level);
    let tail = &sorted_asc[tail_start..];
    tail.iter().sum::<f64>() / tail.len() as f64
}

/// Rank the scenario reserves ascending and average the tail (NAIC / VM-20
/// discrete worst-$k$ convention).
///
/// Selects `tail_start` via [`discrete_cte_tail_start`] and returns the
/// unweighted mean of `ranked[tail_start..]`.
///
/// Any `NaN` scenario reserve (positive or negative sign bit) is ranked at the
/// high end via a strict weak ordering so it always enters the tail and
/// propagates `NaN` to `cte`. A non-finite `cte_level` on a non-empty slice
/// also returns `cte = f64::NAN` rather than silently defaulting to `0.0`.
///
/// For continuous-quantile Rockafellar-Uryasev CVaR (which weights a partial
/// boundary atom fractionally so Wasserstein duality holds identically), see
/// [`crate::optimal_transport::empirical_cte`]. Both conventions agree
/// identically whenever `n * cte_level` is an integer.
pub fn aggregate_cte(scenario_reserves: &[f64], cte_level: f64) -> AggregateCteResult {
    let mut ranked: Vec<(usize, f64)> = scenario_reserves.iter().copied().enumerate().collect();
    ranked.sort_by(|a, b| cmp_f64_nan_high(a.1, b.1));
    let n = ranked.len();
    if n == 0 {
        return AggregateCteResult {
            cte: 0.0,
            ranked,
            tail_start: 0,
            tail_indices: Vec::new(),
        };
    }
    if !cte_level.is_finite() {
        return AggregateCteResult {
            cte: f64::NAN,
            ranked,
            tail_start: n,
            tail_indices: Vec::new(),
        };
    }
    let tail_start = discrete_cte_tail_start(n, cte_level);
    let tail = &ranked[tail_start..];
    let cte = tail.iter().map(|(_, r)| r).sum::<f64>() / tail.len() as f64;
    AggregateCteResult {
        cte,
        tail_indices: tail.iter().map(|(i, _)| *i).collect(),
        tail_start,
        ranked,
    }
}

/// Dual-number aggregate CTE output (`spec/ad-chunking-and-ul-greeks` REQ-201).
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateCteDualResult<const N: usize> {
    /// Mean of the worst `(1 - cte_level)` fraction (primal + `N` tangents).
    pub cte: Dual<f64, N>,
    /// Every scenario as `(scenario index, dual reserve)`, ranked ascending by primal.
    pub ranked: Vec<(usize, Dual<f64, N>)>,
    /// Position in `ranked` where the tail starts.
    pub tail_start: usize,
    /// Scenario indices in `ranked[tail_start..]`.
    pub tail_indices: Vec<usize>,
    /// `true` when the CTE cutoff sits on a tie (`|ranked[tail_start] - ranked[tail_start-1]| <= 1e-12`).
    pub boundary_tie: bool,
}

/// Rank dual scenario reserves ascending by primal value (identical ordering to
/// [`aggregate_cte`]) and average the discrete NAIC upper tail in `Dual<f64, N>`.
pub fn aggregate_cte_dual<const N: usize>(
    scenario_reserves: &[Dual<f64, N>],
    cte_level: f64,
) -> AggregateCteDualResult<N> {
    let mut ranked: Vec<(usize, Dual<f64, N>)> =
        scenario_reserves.iter().copied().enumerate().collect();
    ranked.sort_by(|a, b| cmp_f64_nan_high(a.1.val, b.1.val));
    let n = ranked.len();
    if n == 0 {
        return AggregateCteDualResult {
            cte: Dual::zero(),
            ranked,
            tail_start: 0,
            tail_indices: Vec::new(),
            boundary_tie: false,
        };
    }
    if !cte_level.is_finite() {
        return AggregateCteDualResult {
            cte: Dual::constant(f64::NAN),
            ranked,
            tail_start: n,
            tail_indices: Vec::new(),
            boundary_tie: false,
        };
    }
    let tail_start = discrete_cte_tail_start(n, cte_level);
    let boundary_tie = tail_start > 0 && {
        let cut = ranked[tail_start].1.val;
        let below = ranked[tail_start - 1].1.val;
        cut.is_finite() && below.is_finite() && (cut - below).abs() <= 1e-12 * cut.abs().max(1.0)
    };
    let tail = &ranked[tail_start..];
    let mut sum = Dual::<f64, N>::zero();
    for &(_, r) in tail {
        sum += r;
    }
    let cte = sum / tail.len() as f64;
    AggregateCteDualResult {
        cte,
        tail_indices: tail.iter().map(|(i, _)| *i).collect(),
        tail_start,
        ranked,
        boundary_tie,
    }
}

/// Host-only `DiscountOnlyRho` for one scenario (`0` GPU dispatches, REQ-203):
/// holds primal `ncf` and `earned_rate_monthly` fixed while seeding every annual
/// discount rate with derivative `discount_rate_scale` (`1.0` for direct parallel
/// shift to `discount_rate_annual`, or `1.05` for VM-20 Treasury×1.05 shift).
pub fn gpvad_discount_only_rho_scenario(
    ncf: &[f64],
    inputs: &ScenarioReserveInputs<'_>,
    discount_rate_scale: f64,
) -> ScenarioReserveGeneric<Dual<f64, 1>> {
    let ncf_d: Vec<Dual<f64, 1>> = ncf.iter().copied().map(Dual::constant).collect();
    let earned_d: Vec<Dual<f64, 1>> = inputs
        .earned_rate_monthly
        .iter()
        .copied()
        .map(Dual::constant)
        .collect();
    let disc_d: Vec<Dual<f64, 1>> = inputs
        .discount_rate_annual
        .iter()
        .copied()
        .map(|d| Dual {
            val: d,
            d: [discount_rate_scale],
        })
        .collect();
    gpvad_scenario_reserve_generic(
        &ncf_d,
        &ScenarioReserveInputsGeneric {
            basis: inputs.basis,
            timing: inputs.timing,
            starting_assets: Dual::constant(inputs.starting_assets),
            allocated_pimr: Dual::constant(inputs.allocated_pimr),
            cash_surrender_value: Dual::constant(inputs.cash_surrender_value),
            earned_rate_monthly: &earned_d,
            discount_rate_annual: &disc_d,
        },
    )
}

/// Host-only `DiscountOnlyRho` aggregated across all scenarios at `cte_level`
/// (`0` GPU dispatches, REQ-203).
///
/// Validates that all three per-scenario slices have equal length (failing loudly
/// instead of silently truncating via `.zip`) and returns
/// `(cte_dual, binding_tie_scenarios)`.
#[expect(clippy::too_many_arguments)]
pub fn gpvad_discount_only_rho_cte(
    ncf_per_scenario: &[&[f64]],
    earned_per_scenario: &[&[f64]],
    discount_per_scenario: &[&[f64]],
    basis: RegulatoryBasis,
    timing: CashFlowTiming,
    starting_assets: f64,
    allocated_pimr: f64,
    cash_surrender_value: f64,
    discount_rate_scale: f64,
    cte_level: f64,
) -> Result<(AggregateCteDualResult<1>, usize), String> {
    if ncf_per_scenario.len() != earned_per_scenario.len()
        || ncf_per_scenario.len() != discount_per_scenario.len()
    {
        return Err(format!(
            "gpvad_discount_only_rho_cte scenario count mismatch: ncf={}, earned={}, discount={}",
            ncf_per_scenario.len(),
            earned_per_scenario.len(),
            discount_per_scenario.len(),
        ));
    }
    let mut reserves = Vec::with_capacity(ncf_per_scenario.len());
    let mut binding_tie_scenarios = 0_usize;
    for ((ncf, earned), disc) in ncf_per_scenario
        .iter()
        .zip(earned_per_scenario.iter())
        .zip(discount_per_scenario.iter())
    {
        let sr = gpvad_discount_only_rho_scenario(
            ncf,
            &ScenarioReserveInputs {
                basis,
                timing,
                starting_assets,
                allocated_pimr,
                cash_surrender_value,
                earned_rate_monthly: earned,
                discount_rate_annual: disc,
            },
            discount_rate_scale,
        );
        if sr.binding_tie {
            binding_tie_scenarios += 1;
        }
        reserves.push(sr.reserve);
    }
    Ok((
        aggregate_cte_dual(&reserves, cte_level),
        binding_tie_scenarios,
    ))
}

/// The stochastic reserve with its post-CTE adjustments kept distinct
/// (REQ-111): VM-20 §5.E adds an amount for material risks not in the
/// cash-flow models and §5.F subtracts the allocated PIMR balance *after*
/// the CTE. Neither is computed here; the type leaves room for them so the
/// CTE is never presented as the final reserve.
#[derive(Debug, Clone, PartialEq)]
pub struct StochasticReserve {
    pub cte: AggregateCteResult,
    /// VM-20 §5.E additional amount for material risks not modelled.
    pub additional_risk_amount: f64,
    /// VM-20 §5.F allocated PIMR balance, subtracted after the CTE (under
    /// VM-21/22 PIMR is already inside each scenario reserve — leave 0).
    pub allocated_pimr: f64,
}

impl StochasticReserve {
    /// CTE amount plus the additional amount less allocated PIMR.
    pub fn reserve(&self) -> f64 {
        self.cte.cte + self.additional_risk_amount - self.allocated_pimr
    }
}

// ────────────────────────────────────────────────────────────────────────
// PR-3: starting assets, discount-path source, allocation, provenance
// ────────────────────────────────────────────────────────────────────────

/// Where the starting-asset amount `A0` came from (design §1.6). `A0` enters
/// the reserve directly (REQ-301), so its source is manifest provenance, not
/// a modelling detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartingAssetBasis {
    /// The supplied net premium reserve — formulaic, and also the VM-20 floor
    /// the stochastic reserve is compared against.
    Npr,
    /// The deterministic reserve: the same projection on the prescribed
    /// scenario, present-valued at the **net asset earned rate** (VM-20 §4.A,
    /// §7.H.3) — not the stochastic reserve's Treasury × 1.05 path (REQ-302).
    /// See [`deterministic_reserve_pv`].
    DeterministicReserve,
    /// A caller-supplied statement value — the honest default for a real
    /// block whose assets are known.
    Explicit,
}

impl StartingAssetBasis {
    /// Manifest label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Npr => "npr",
            Self::DeterministicReserve => "deterministic_reserve",
            Self::Explicit => "explicit",
        }
    }
}

/// The resolved starting assets: the basis that produced the amount and the
/// amount itself, kept together so a config cannot carry one without the
/// other.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StartingAssets {
    pub basis: StartingAssetBasis,
    pub amount: f64,
}

impl StartingAssets {
    /// A caller-supplied statement value.
    pub fn explicit(amount: f64) -> Self {
        Self {
            basis: StartingAssetBasis::Explicit,
            amount,
        }
    }

    /// A supplied net premium reserve.
    pub fn npr(amount: f64) -> Self {
        Self {
            basis: StartingAssetBasis::Npr,
            amount,
        }
    }

    /// A deterministic-reserve seed (see `gpu::aggregate::deterministic_reserve_seed`).
    pub fn deterministic_reserve(amount: f64) -> Self {
        Self {
            basis: StartingAssetBasis::DeterministicReserve,
            amount,
        }
    }
}

impl Default for StartingAssets {
    /// Explicit zero: no assets held against the block.
    fn default() -> Self {
        Self::explicit(0.0)
    }
}

/// Which prescribed path a discount table was derived from. The DR and SR
/// discount paths differ **by prescription** (REQ-302): a table built for
/// one must not present-value the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscountPathSource {
    /// VM-20 §7.H.4 — one-year Treasury at the beginning of each projection
    /// year × 1.05: the stochastic-reserve path.
    Vm20Treasury105,
    /// VM-20 §7.H.3 — the net asset earned rate of the model segment: the
    /// deterministic-reserve path.
    NetAssetEarnedRate,
    /// A flat caller-supplied rate (self-tests and demos only).
    Flat,
}

impl DiscountPathSource {
    /// Manifest label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vm20Treasury105 => "vm20_treasury_x1.05",
            Self::NetAssetEarnedRate => "net_asset_earned_rate",
            Self::Flat => "flat",
        }
    }
}

/// How the block's aggregate amounts (reserve, starting assets) are split
/// back to policies (design §1.5, REQ-303).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationBasis {
    /// Pro rata to inforce-weighted account value. Additive by construction;
    /// a block with no positive weight splits equally (the documented
    /// fallback — never a divide by zero).
    AccountValue,
    /// **Reserved, not implemented.** Account value is anti-correlated with
    /// the risk that produces the reserve: on UL with a no-lapse guarantee
    /// the policies driving the tail deficiency are the ones whose AV has run
    /// down (the kernel stops projecting a pair at `av <= 0`), so they attract
    /// near-zero allocation while well-funded policies absorb the reserve.
    /// A tail-contribution basis would allocate each policy its share of the
    /// deficiency in the biting scenarios, which needs per-policy cash flows
    /// the aggregate kernel deliberately does not emit (design §2.1). Deferred
    /// on the kernel path until a consumer needs the split for something other
    /// than reporting; selecting it fails at config time
    /// ([`Self::ensure_v1_supported`]). The in-process recipe path, which
    /// has per-policy per-scenario cash flows, implements it
    /// (`insurance_core::alm::gpvad_block`, recipe-path-gpvad PR-2): pro rata
    /// to each policy's mean present value of net outflows over the biting
    /// scenarios.
    TailContribution,
}

impl AllocationBasis {
    /// Manifest label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AccountValue => "account_value",
            Self::TailContribution => "tail_contribution",
        }
    }

    /// Config-time gate: the basis wired in v1.
    pub fn ensure_v1_supported(self) -> Result<(), String> {
        match self {
            Self::AccountValue => Ok(()),
            Self::TailContribution => Err(
                "allocation basis tail_contribution is reserved: the aggregate kernel emits no \
                 per-policy cash flows to attribute the tail deficiency from (design §1.5); use \
                 account_value (spec/aggregate-gpvad-reserve)"
                    .to_string(),
            ),
        }
    }

    /// Split `total` across `weights` (non-negative; one per policy) — the
    /// caller supplies the weights the basis prescribes (account value, or
    /// tail-mean present value of net outflows). Sums back to `total` within
    /// f64 rounding. All-zero weights split equally; no policies allocate
    /// nothing. The kernel path's config gate ([`Self::ensure_v1_supported`])
    /// is separate: it refuses the basis it cannot weight, not the arithmetic.
    pub fn allocate(self, total: f64, weights: &[f64]) -> Result<Vec<f64>, String> {
        if weights.is_empty() {
            return Ok(Vec::new());
        }
        let sum: f64 = weights.iter().map(|w| w.max(0.0)).sum();
        Ok(if sum > 0.0 {
            weights.iter().map(|w| total * w.max(0.0) / sum).collect()
        } else {
            vec![total / weights.len() as f64; weights.len()]
        })
    }
}

/// The deterministic reserve of one scenario's aggregate net cash flow
/// (VM-20 §4.A): the present value of net **outflows**, discounted at the
/// net asset earned rate (§7.H.3) under `timing`. With assets opening at
/// zero and growing at the same rate they are discounted at, this is exactly
/// the present value of the terminal accumulated deficiency — the §4.B
/// "starting assets that liquidate all future benefits by the end of the
/// horizon" — so a block seeded with it defeases at the horizon by
/// construction. PIMR (§4.A) is the caller's post-adjustment.
pub fn deterministic_reserve_pv(
    ncf: &[f64],
    earned_rate_monthly: &[f64],
    timing: CashFlowTiming,
) -> f64 {
    let rate_at = |m: usize| -> f64 {
        if earned_rate_monthly.is_empty() {
            0.0
        } else {
            earned_rate_monthly[m.min(earned_rate_monthly.len() - 1)]
        }
    };
    let mut pv_inflows = 0.0;
    let mut discount = 1.0;
    for (m, &flow) in ncf.iter().enumerate() {
        let growth = 1.0 + rate_at(m);
        match timing {
            // The flow arrives at the start of the month: discounted to the
            // projection start through the months before it.
            CashFlowTiming::BeginningOfMonth => {
                pv_inflows += flow * discount;
                discount /= growth;
            }
            CashFlowTiming::EndOfMonth => {
                discount /= growth;
                pv_inflows += flow * discount;
            }
        }
    }
    -pv_inflows
}

/// Which liability model tier produced a reserve (`spec/gpu-kernel-parity`,
/// Wave 3 / A5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveModelTier {
    /// Full product engine (`flexible-engine` / `policy_month` CPU driver).
    #[default]
    FullEngine,
    /// High-throughput stochastic kernel (IR-generated WGSL / Rust mirror).
    SimplifiedKernel,
}

impl ReserveModelTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FullEngine => "full_engine",
            Self::SimplifiedKernel => "simplified_kernel",
        }
    }
}

/// Company election for how stochastic policies within an ALM block are
/// grouped before CTE aggregation (F3).
///
/// Applied uniformly across every dispatch path (`SimplifiedKernel` and
/// `FullEngine`) and recorded on `RunManifest.cte_aggregation_grouping` so
/// CTE grouping is never an accidental side effect of kernel dispatch order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CteAggregationGrouping {
    /// One combined CTE over the entire ALM block. Mixed-family blocks
    /// refuse split-CTE kernel dispatch consistently regardless of whether a
    /// dispatcher is attached.
    #[default]
    Block,
    /// Separate CTE per product family (`ul`, `iul`, `va`, `rila`), summed
    /// across families within the block on every path.
    ProductFamily,
    /// Separate CTE per `product_key`, summed across products within the
    /// block on every path.
    ProductKey,
}

impl CteAggregationGrouping {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::ProductFamily => "product_family",
            Self::ProductKey => "product_key",
        }
    }
}

/// How monthly policy cash flows were accumulated across the block prior to
/// GPVAD and CTE evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccumulationMode {
    /// Legacy or unrecorded accumulation mode (used when deserializing
    /// pre-E4 manifests that omitted `accumulation_mode`, so old GPU runs are
    /// never misclassified as `ExactCpuF64`).
    #[default]
    Unspecified,
    /// Exact `f64` Neumaier-compensated accumulation on the CPU reference path.
    ExactCpuF64,
    /// Zero-atomic `f32` workgroup tree-reduction + Neumaier-compensated tile
    /// accumulation on the GPU, folded into `f64` on host readback.
    GpuWorkgroupF32Neumaier,
}

impl AccumulationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::ExactCpuF64 => "exact_cpu_f64",
            Self::GpuWorkgroupF32Neumaier => "gpu_workgroup_f32_neumaier",
        }
    }
}

/// What the run manifest records about one aggregate stochastic reserve
/// (REQ-305): everything the statistic depends on beyond the assumption
/// files, because a reserve seeded with starting assets is not reproducible
/// from assumptions alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateReserveProvenance {
    /// [`RegulatoryBasis`] label.
    pub regulatory_basis: String,
    /// [`StartingAssetBasis`] label.
    pub starting_asset_basis: String,
    /// The `A0` the scenario reserves were seeded with.
    pub starting_assets: f64,
    /// [`DiscountPathSource`] label of the table that present-valued the
    /// deficiencies.
    pub discount_path_source: String,
    /// [`CashFlowTiming`] label (design D-2).
    pub cash_flow_timing: String,
    /// CTE level the scenario reserves were averaged over.
    pub cte_level: f64,
    /// Scenarios in the run.
    pub num_scenarios: u32,
    /// [`AllocationBasis`] label.
    pub allocation_basis: String,
    /// Accumulator workgroup tiles (device runs; 1 on the CPU reference).
    /// Accepts legacy `"num_banks"` key when deserializing pre-E3 manifests.
    #[serde(default, alias = "num_banks")]
    pub num_tiles: u32,
    /// How monthly cash flows were accumulated across policies (`ExactCpuF64`
    /// on CPU reference runs, `GpuWorkgroupF32Neumaier` on GPU device runs).
    #[serde(default)]
    pub accumulation_mode: AccumulationMode,
    /// Adjustments applied after the CTE (VM-20 §5.E additional risk amount
    /// less §5.F allocated PIMR). Zero in v1: the block reserve is the CTE.
    pub post_cte_adjustment: f64,
    /// recipe-path-gpvad D-3: where the roll-forward's earned path came from
    /// (`recipe_naer_config` or the flat `block_asset_model` fallback). `None`
    /// on the kernel path, whose earned path is the A/L roll-forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earned_rate_source: Option<String>,
    /// Model tier that produced this reserve (`spec/gpu-kernel-parity` A5).
    #[serde(default)]
    pub model_tier: ReserveModelTier,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs<'a>(
        basis: RegulatoryBasis,
        timing: CashFlowTiming,
        a0: f64,
        earned: &'a [f64],
        discount: &'a [f64],
    ) -> ScenarioReserveInputs<'a> {
        ScenarioReserveInputs {
            basis,
            timing,
            starting_assets: a0,
            allocated_pimr: 0.0,
            cash_surrender_value: 0.0,
            earned_rate_monthly: earned,
            discount_rate_annual: discount,
        }
    }

    /// Geometric sum `Σ_{k=1..n} g^k`.
    fn annuity_due_accum(g: f64, n: u32) -> f64 {
        (1..=n).map(|k| g.powi(k as i32)).sum()
    }

    /// REQ-101 / REQ-108: analytic fixture — flat rates, no decrements,
    /// inflow-positive early (+100 for a year) and outflow late (−500 for a
    /// year), `A0 = 1000`. Hand-computed under beginning-of-month timing:
    /// `A[12] = A0·g¹² + 100·Σg^k`, `A[24] = A[12]·g¹² − 500·Σg^k`, the
    /// deficiency binds at month 24, and the reserve carries the `A0 +` term.
    #[test]
    fn analytic_fixture_matches_closed_form_including_starting_assets() {
        let i: f64 = 0.004;
        let g: f64 = 1.0 + i;
        let earned = vec![i; 24];
        let discount = vec![0.05, 0.05];
        let mut ncf = vec![100.0; 12];
        ncf.extend(vec![-500.0; 12]);
        let a0 = 1000.0;

        let a12 = a0 * g.powi(12) + 100.0 * annuity_due_accum(g, 12);
        let a24 = a12 * g.powi(12) - 500.0 * annuity_due_accum(g, 12);
        assert!(a24 < 0.0, "the fixture must run a deficiency: {a24}");
        let pv12 = -a12 / 1.05;
        let pv24 = -a24 / (1.05 * 1.05);
        let expected_gpvad = pv24.max(pv12).max(-a0);
        let expected = a0 + expected_gpvad;

        let r = gpvad_scenario_reserve(
            &ncf,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                a0,
                &earned,
                &discount,
            ),
        );
        assert!((r.gpvad - expected_gpvad).abs() <= 1e-9 * expected_gpvad.abs());
        assert!(
            (r.reserve - expected).abs() <= 1e-9 * expected,
            "{} vs {expected}",
            r.reserve
        );
        assert_eq!(r.binding_point.month, 24, "the late outflows bind");
        assert!(
            r.reserve > r.gpvad,
            "the reserve carries A0 on top of the GPVAD"
        );
        assert!(!r.floored_at_csv);

        // REQ-108: the same magnitudes with the signs flipped (outflow early,
        // inflow late) bind early instead — a silent sign inversion would
        // move the binding point.
        let flipped: Vec<f64> = ncf.iter().map(|v| -v).collect();
        let f = gpvad_scenario_reserve(
            &flipped,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                a0,
                &earned,
                &discount,
            ),
        );
        assert_eq!(f.binding_point.month, 12);
        assert!(f.reserve < r.reserve);
    }

    /// REQ-102: assets that exactly defease the liability leave a zero
    /// deficiency at the horizon and `Resv = A0` — not zero.
    #[test]
    fn defeasance_identity_returns_starting_assets() {
        let i: f64 = 0.005;
        let g: f64 = 1.0 + i;
        let n = 24;
        let earned = vec![i; n];
        let ncf = vec![-100.0; n];
        // Beginning-of-month: A[n] = A0·gⁿ − 100·Σ_{k=1..n} g^k = 0.
        let a0 = 100.0 * annuity_due_accum(g, n as u32) / g.powi(n as i32);
        let r = gpvad_scenario_reserve(
            &ncf,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                a0,
                &earned,
                &[0.03],
            ),
        );
        assert!(r.gpvad.abs() < 1e-9, "gpvad {}", r.gpvad);
        assert!((r.reserve - a0).abs() < 1e-9, "{} vs {a0}", r.reserve);
    }

    /// REQ-103: the discount path is an independent input — changing it
    /// with the earned rate held fixed changes the reserve.
    #[test]
    fn discount_path_is_independent_of_the_earned_rate() {
        let earned = vec![0.004; 24];
        let mut ncf = vec![100.0; 12];
        ncf.extend(vec![-500.0; 12]);
        let low = gpvad_scenario_reserve(
            &ncf,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                1000.0,
                &earned,
                &[0.02, 0.02],
            ),
        );
        let high = gpvad_scenario_reserve(
            &ncf,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                1000.0,
                &earned,
                &[0.08, 0.08],
            ),
        );
        assert!(
            high.reserve < low.reserve,
            "higher prescribed rates ⇒ smaller PV of deficiency"
        );
    }

    /// REQ-104: evaluation points are annual. A mid-year dip that recovers
    /// by the year end must not be the reserve; a monthly-evaluation
    /// implementation would return the larger intra-year value.
    #[test]
    fn deficiency_is_evaluated_at_year_ends_not_monthly() {
        let earned = vec![0.0; 12];
        // Month 5 dumps −1000, months 6..11 recover +200 each ⇒ A dips to
        // −900 at month 5 and ends the year at +300.
        let mut ncf = vec![0.0; 12];
        ncf[5] = -1000.0;
        for v in &mut ncf[6..12] {
            *v = 200.0;
        }
        let a0 = 100.0;
        let r = gpvad_scenario_reserve(
            &ncf,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                a0,
                &earned,
                &[0.0],
            ),
        );
        // Year end: A = 100 − 1000 + 1200 = 300 ⇒ pv −300; start: −100 ⇒ binds.
        let intra_year_max = 900.0;
        assert_eq!(r.binding_point.month, 0);
        assert_eq!(r.gpvad, -a0);
        assert!(r.gpvad < intra_year_max);
        assert_eq!(
            r.reserve, 0.0,
            "VM-20's start-date point bounds the reserve at zero"
        );
    }

    /// REQ-105: VM-21/22 floor each scenario reserve at aggregate CSV; VM-20
    /// applies no floor.
    #[test]
    fn csv_floor_applies_under_vm21_only() {
        let earned = vec![0.0; 12];
        let ncf = vec![10.0; 12]; // over-funded: assets only grow
        let mut in21 = inputs(
            RegulatoryBasis::Vm21,
            CashFlowTiming::EndOfMonth,
            500.0,
            &earned,
            &[0.0],
        );
        in21.cash_surrender_value = 450.0;
        let r21 = gpvad_scenario_reserve(&ncf, &in21);
        // Unfloored: 500 + (−620) = −120 < CSV.
        assert!(r21.floored_at_csv);
        assert_eq!(r21.reserve, 450.0);
        assert_eq!(r21.gpvad, -620.0, "the signed GPVAD is reported as-is");

        let mut in20 = in21;
        in20.basis = RegulatoryBasis::Vm20;
        let r20 = gpvad_scenario_reserve(&ncf, &in20);
        assert!(!r20.floored_at_csv);
        // VM-20: start point −500 beats −620 ⇒ reserve 0, no CSV floor.
        assert_eq!(r20.reserve, 0.0);
    }

    /// VM-21 §4.B: PIMR comes off inside the scenario reserve; VM-20 leaves
    /// it to the post-CTE adjustment.
    #[test]
    fn pimr_is_per_scenario_under_vm21_and_post_cte_under_vm20() {
        let earned = vec![0.0; 12];
        let ncf = vec![-50.0; 12];
        let mut i21 = inputs(
            RegulatoryBasis::Vm21,
            CashFlowTiming::EndOfMonth,
            100.0,
            &earned,
            &[0.0],
        );
        i21.allocated_pimr = 30.0;
        let r21 = gpvad_scenario_reserve(&ncf, &i21);
        // A[12] = 100 − 600 = −500 ⇒ gpvad 500; reserve = 100 + 500 − 30.
        assert_eq!(r21.reserve, 570.0);
        let mut i20 = i21;
        i20.basis = RegulatoryBasis::Vm20;
        assert_eq!(gpvad_scenario_reserve(&ncf, &i20).reserve, 600.0);
    }

    /// REQ-106: value identical to the interim per-policy CTE algorithm, and
    /// the indices are exactly the tail members.
    #[test]
    fn aggregate_cte_matches_the_interim_ranking_and_names_the_tail() {
        fn interim(reserves: &mut [f64], cte_level: f64) -> f64 {
            if reserves.is_empty() {
                return 0.0;
            }
            reserves.sort_by(|a, b| cmp_f64_nan_high(*a, *b));
            let n = reserves.len();
            let tail_start = (n as f64 * cte_level).floor() as usize;
            let tail = &reserves[tail_start..];
            if tail.is_empty() {
                *reserves.last().unwrap()
            } else {
                tail.iter().sum::<f64>() / tail.len() as f64
            }
        }
        let reserves = [5.0, 1.0, 9.0, 3.0, 7.0, 2.0, 8.0, 4.0, 6.0, 10.0];
        for level in [0.0, 0.5, 0.7, 0.9, 0.95, 1.0] {
            let mut copy = reserves.to_vec();
            let expected = interim(&mut copy, level);
            let got = aggregate_cte(&reserves, level);
            assert_eq!(got.cte, expected, "level {level}");
            // The tail is the top (n − tail_start) reserves, by index.
            let mut expected_tail: Vec<usize> = got.ranked[got.tail_start..]
                .iter()
                .map(|(i, _)| *i)
                .collect();
            expected_tail.sort_unstable();
            let mut got_tail = got.tail_indices.clone();
            got_tail.sort_unstable();
            assert_eq!(got_tail, expected_tail);
        }
        let r = aggregate_cte(&reserves, 0.7);
        assert_eq!(
            r.tail_indices,
            vec![6, 2, 9],
            "worst 30% ascending: 8, 9, 10"
        );
        assert_eq!(r.cte, 9.0);
        assert_eq!(aggregate_cte(&[], 0.7).cte, 0.0);
    }

    /// REQ-109: the two timings differ materially on an 840-month fixture,
    /// and both enums round-trip through serde.
    #[test]
    fn cash_flow_timing_is_material_and_round_trips() {
        let i = (1.04_f64).powf(1.0 / 12.0) - 1.0;
        let earned = vec![i; 840];
        let ncf = vec![-100.0; 840];
        let discount = vec![0.05; 70];
        let bom = gpvad_scenario_reserve(
            &ncf,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                0.0,
                &earned,
                &discount,
            ),
        );
        let eom = gpvad_scenario_reserve(
            &ncf,
            &inputs(
                RegulatoryBasis::Vm20,
                CashFlowTiming::EndOfMonth,
                0.0,
                &earned,
                &discount,
            ),
        );
        let rel = (bom.reserve - eom.reserve).abs() / eom.reserve;
        assert!(rel > 1e-3, "timings must differ materially: {rel}");

        for t in [CashFlowTiming::BeginningOfMonth, CashFlowTiming::EndOfMonth] {
            let json = serde_json::to_string(&t).unwrap();
            assert_eq!(serde_json::from_str::<CashFlowTiming>(&json).unwrap(), t);
        }
        for b in [
            RegulatoryBasis::Vm20,
            RegulatoryBasis::Vm21,
            RegulatoryBasis::Vm22,
        ] {
            let json = serde_json::to_string(&b).unwrap();
            assert_eq!(serde_json::from_str::<RegulatoryBasis>(&json).unwrap(), b);
        }
        assert_eq!(
            serde_json::to_string(&RegulatoryBasis::Vm20).unwrap(),
            "\"vm20\""
        );
    }

    /// REQ-110: compensated accumulation across chunks survives a
    /// cancellation-engineered sequence that plain f64 summation does not.
    #[test]
    fn cross_chunk_accumulation_is_compensated() {
        let mut agg = AggregateCashFlows::new(2, 3);
        // Each cell sees, per round: +1e12, +1e−3, −1e12, +1e−3 — the exact
        // total per round is 2e−3. At block-scale magnitude (1e12) the ulp is
        // ~1.2e−4, so every small add rounds and plain summation drifts by
        // orders more than 1e−6 over the rounds; compensation recovers it.
        let rounds = 1000;
        let pattern = [1e12, 1e-3, -1e12, 1e-3];
        let mut naive = vec![0.0_f64; 6];
        for _ in 0..rounds {
            for &v in &pattern {
                let chunk = vec![v; 6];
                agg.accumulate_chunk(&chunk);
                for n in &mut naive {
                    *n += v;
                }
            }
        }
        let exact = 2e-3 * rounds as f64;
        for m in 0..2 {
            for s in 0..3 {
                assert!(
                    (agg.get(m, s) - exact).abs() < 1e-6,
                    "cell ({m},{s}) = {}",
                    agg.get(m, s)
                );
            }
        }
        assert!(
            (naive[0] - exact).abs() > 1e-6,
            "the fixture must bite plain summation: {}",
            naive[0]
        );
        // Single-cell adds use the same compensation.
        let mut one = AggregateCashFlows::new(1, 1);
        for _ in 0..rounds {
            for &v in &pattern {
                one.add(0, 0, v);
            }
        }
        assert!((one.get(0, 0) - exact).abs() < 1e-6);
    }

    /// The carrier is month-major, inflow-positive, and hands back a
    /// scenario's monthly series.
    #[test]
    fn carrier_layout_and_scenario_series() {
        let mut agg = AggregateCashFlows::new(3, 2);
        agg.add(0, 1, 5.0);
        agg.add(2, 1, -7.0);
        assert_eq!(agg.index(2, 1), 5);
        assert_eq!(agg.to_vec(), vec![0.0, 5.0, 0.0, 0.0, 0.0, -7.0]);
        let mut series = Vec::new();
        agg.scenario_series(1, &mut series);
        assert_eq!(series, vec![5.0, 0.0, -7.0]);
        agg.scenario_series(0, &mut series);
        assert_eq!(series, vec![0.0, 0.0, 0.0]);
    }

    /// REQ-111: the CTE and the post-CTE adjustments are distinct fields.
    #[test]
    fn stochastic_reserve_keeps_post_cte_adjustments_distinct() {
        let cte = aggregate_cte(&[100.0, 200.0, 300.0, 400.0], 0.5);
        assert_eq!(cte.cte, 350.0);
        let sr = StochasticReserve {
            cte,
            additional_risk_amount: 25.0,
            allocated_pimr: 10.0,
        };
        assert_eq!(sr.reserve(), 365.0);
        assert_eq!(sr.cte.cte, 350.0);
    }

    /// REQ-001: the v1 gate accepts VM-20 and refuses the others loudly.
    #[test]
    fn v1_basis_gate() {
        assert!(RegulatoryBasis::Vm20.ensure_v1_supported().is_ok());
        let err = RegulatoryBasis::Vm21.ensure_v1_supported().unwrap_err();
        assert!(err.contains("Vm21") && err.contains("NAER"), "{err}");
        assert!(RegulatoryBasis::Vm22.ensure_v1_supported().is_err());
    }

    // ── PR-3 ──────────────────────────────────────────────────────────

    /// REQ-301: `A0` enters the reserve directly. A block defeased at the
    /// model start (its whole starting-asset balance paid out in month 0, no
    /// other flows) has zero accumulated deficiency at every later point, so
    /// its reserve is exactly `A0` — and moves one for one with it.
    #[test]
    fn reserve_moves_one_for_one_with_starting_assets_when_deficiency_is_zero() {
        let earned = vec![0.004; 36];
        let discount = vec![0.05; 3];
        for a0 in [0.0, 1_000.0, 250_000.0, 3.5e6] {
            let mut ncf = vec![0.0; 36];
            ncf[0] = -a0;
            let r = gpvad_scenario_reserve(
                &ncf,
                &inputs(
                    RegulatoryBasis::Vm20,
                    CashFlowTiming::BeginningOfMonth,
                    a0,
                    &earned,
                    &discount,
                ),
            );
            assert!((r.gpvad).abs() < 1e-9, "a0={a0}: gpvad {}", r.gpvad);
            assert!(
                (r.reserve - a0).abs() < 1e-9,
                "a0={a0}: reserve {}",
                r.reserve
            );
        }
    }

    /// The starting-asset record keeps basis and amount together and labels
    /// every basis for the manifest.
    #[test]
    fn starting_assets_carry_their_basis() {
        assert_eq!(StartingAssets::default(), StartingAssets::explicit(0.0));
        assert_eq!(StartingAssets::npr(10.0).basis, StartingAssetBasis::Npr);
        assert_eq!(
            StartingAssets::deterministic_reserve(10.0).basis,
            StartingAssetBasis::DeterministicReserve
        );
        assert_eq!(StartingAssetBasis::Npr.as_str(), "npr");
        assert_eq!(
            StartingAssetBasis::DeterministicReserve.as_str(),
            "deterministic_reserve"
        );
        assert_eq!(StartingAssetBasis::Explicit.as_str(), "explicit");
        assert_eq!(
            DiscountPathSource::Vm20Treasury105.as_str(),
            "vm20_treasury_x1.05"
        );
        assert_eq!(
            DiscountPathSource::NetAssetEarnedRate.as_str(),
            "net_asset_earned_rate"
        );
        assert_eq!(CashFlowTiming::EndOfMonth.as_str(), "end_of_month");
        assert_eq!(RegulatoryBasis::Vm20.as_str(), "vm20");
    }

    /// VM-20 §4.A: the DR is the present value of net outflows at the net
    /// asset earned rate. Flat 12% (1%/month), two flows.
    #[test]
    fn deterministic_reserve_pv_matches_hand_computation() {
        let earned = vec![0.01; 24];
        let mut ncf = vec![0.0; 24];
        ncf[0] = 100.0; // premium at the start of month 1
        ncf[11] = -500.0; // claim in month 12
        // Beginning of month: month-1 flow undiscounted, month-12 flow
        // discounted 11 months.
        let bom = deterministic_reserve_pv(&ncf, &earned, CashFlowTiming::BeginningOfMonth);
        let expected_bom = -(100.0 - 500.0 / 1.01f64.powi(11));
        assert!((bom - expected_bom).abs() < 1e-9, "{bom} vs {expected_bom}");
        // End of month: every flow discounted one more month.
        let eom = deterministic_reserve_pv(&ncf, &earned, CashFlowTiming::EndOfMonth);
        assert!((eom - expected_bom / 1.01).abs() < 1e-9, "{eom}");
        // No rate ⇒ plain sum of outflows.
        assert!(
            (deterministic_reserve_pv(&ncf, &[], CashFlowTiming::EndOfMonth) - 400.0).abs() < 1e-12
        );
    }

    /// The DR seed defeases at the horizon: rolling `A0 = DR` forward at the
    /// NAER against the same flows leaves exactly zero assets at the end, so
    /// with the deficiency peaking there the GPVAD reserve at the NAER path
    /// equals the DR (REQ-302's "same projection, different discount path").
    #[test]
    fn deterministic_reserve_seed_defeases_at_the_horizon() {
        let earned: Vec<f64> = (0..48).map(|m| 0.003 + 0.0005 * (m % 7) as f64).collect();
        // Monotone net outflows so the terminal point binds.
        let ncf: Vec<f64> = (0..48).map(|m| -(1_000.0 + 25.0 * m as f64)).collect();
        for timing in [CashFlowTiming::BeginningOfMonth, CashFlowTiming::EndOfMonth] {
            let dr = deterministic_reserve_pv(&ncf, &earned, timing);
            // NAER per projection year, annualised from the monthly path.
            let naer: Vec<f64> = (0..4)
                .map(|y| {
                    earned[y * 12..(y + 1) * 12]
                        .iter()
                        .fold(1.0, |acc, r| acc * (1.0 + r))
                        - 1.0
                })
                .collect();
            let r = gpvad_scenario_reserve(
                &ncf,
                &inputs(RegulatoryBasis::Vm20, timing, dr, &earned, &naer),
            );
            assert_eq!(r.binding_point.month, 48, "{timing:?}");
            assert!(
                r.binding_point.pv_deficiency.abs() < 1e-6,
                "{timing:?}: {}",
                r.binding_point.pv_deficiency
            );
            assert!(
                (r.reserve - dr).abs() < 1e-6,
                "{timing:?}: {} vs {dr}",
                r.reserve
            );
        }
    }

    /// REQ-303: both sum identities and the zero-weight fallback.
    #[test]
    fn allocation_sums_to_total_and_guards_zero_weights() {
        let weights = vec![120_000.0, 0.0, 35_000.5, 1e-3, 999_999.0];
        for total in [0.0, 1.0, 1.7e6, -25_000.0] {
            let alloc = AllocationBasis::AccountValue
                .allocate(total, &weights)
                .unwrap();
            assert_eq!(alloc.len(), weights.len());
            let sum: f64 = alloc.iter().sum();
            assert!(
                (sum - total).abs() <= 1e-9 * total.abs().max(1.0),
                "{sum} vs {total}"
            );
            assert_eq!(alloc[1], 0.0);
        }
        // Zero-AV block: equal split, never NaN.
        let alloc = AllocationBasis::AccountValue
            .allocate(90.0, &[0.0; 3])
            .unwrap();
        assert_eq!(alloc, vec![30.0; 3]);
        // Negative weights are clamped, not propagated.
        let alloc = AllocationBasis::AccountValue
            .allocate(10.0, &[-5.0, 5.0])
            .unwrap();
        assert_eq!(alloc, vec![0.0, 10.0]);
        assert!(
            AllocationBasis::AccountValue
                .allocate(1.0, &[])
                .unwrap()
                .is_empty()
        );
        // The gate is the kernel config's, not the arithmetic's.
        assert_eq!(
            AllocationBasis::TailContribution
                .allocate(10.0, &[1.0, 3.0])
                .unwrap(),
            vec![2.5, 7.5]
        );
        assert!(
            AllocationBasis::TailContribution
                .ensure_v1_supported()
                .is_err()
        );
        assert_eq!(AllocationBasis::AccountValue.as_str(), "account_value");
    }

    #[test]
    fn scenario_reserve_propagates_nan_instead_of_silently_dropping() {
        let earned = [0.002; 24];
        let discount = [0.04; 2];

        // NaN cash flow in year 1 must poison gpvad and reserve even when year 0
        // (VM-20 model start) and year 2 are finite.
        let mut ncf = vec![-10.0; 24];
        ncf[5] = f64::NAN;
        let in_vm20 = inputs(
            RegulatoryBasis::Vm20,
            CashFlowTiming::EndOfMonth,
            100.0,
            &earned,
            &discount,
        );
        let r = gpvad_scenario_reserve(&ncf, &in_vm20);
        assert!(r.gpvad.is_nan(), "expected NaN gpvad, got {}", r.gpvad);
        assert!(
            r.reserve.is_nan(),
            "expected NaN reserve, got {}",
            r.reserve
        );

        // NaN CSV floor under VM-21 must propagate NaN rather than being ignored.
        let mut inputs_csv = inputs(
            RegulatoryBasis::Vm21,
            CashFlowTiming::EndOfMonth,
            100.0,
            &earned,
            &discount,
        );
        inputs_csv.cash_surrender_value = f64::NAN;
        let r_csv = gpvad_scenario_reserve(&[-10.0; 24], &inputs_csv);
        assert!(
            r_csv.reserve.is_nan(),
            "expected NaN reserve with NaN CSV floor, got {}",
            r_csv.reserve
        );
        assert!(!r_csv.floored_at_csv);
    }

    #[test]
    fn aggregate_cte_handles_pos_and_neg_nan_and_non_finite_level() {
        let neg_nan = f64::from_bits(f64::NAN.to_bits() | (1u64 << 63));
        assert!(neg_nan.is_nan() && neg_nan.is_sign_negative());

        for bad in [f64::NAN, neg_nan] {
            let r = aggregate_cte(&[100.0, bad, 200.0, 300.0, 400.0], 0.80);
            assert!(
                r.cte.is_nan(),
                "NaN scenario reserve must enter tail and yield NaN CTE (got {})",
                r.cte
            );
            assert!(
                r.ranked.last().unwrap().1.is_nan(),
                "NaN must rank at the high end regardless of sign bit"
            );
        }

        for bad_level in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let r = aggregate_cte(&[100.0, 200.0, 300.0], bad_level);
            assert!(
                r.cte.is_nan(),
                "non-finite cte_level {bad_level} must yield NaN CTE (got {})",
                r.cte
            );
        }
    }

    #[test]
    fn discrete_cte_from_sorted_ascending_matches_aggregate_cte() {
        assert_eq!(discrete_cte_from_sorted_ascending(&[], 0.70), 0.0);
        assert!(discrete_cte_from_sorted_ascending(&[1.0, 2.0], f64::NAN).is_nan());
        for n in [1usize, 3, 10, 16, 29, 100] {
            let sorted: Vec<f64> = (1..=n).map(|i| i as f64 * 12.5).collect();
            for &level in &[0.0, 0.50, 0.70, 0.90, 1.0] {
                let direct = discrete_cte_from_sorted_ascending(&sorted, level);
                let agg = aggregate_cte(&sorted, level).cte;
                assert!(
                    (direct - agg).abs() < 1e-12,
                    "mismatch at n={n}, level={level}: direct={direct} vs agg={agg}"
                );
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn gpvad_pin_fixture() -> (
        Vec<f64>,
        Vec<f64>,
        Vec<f64>,
        Vec<Dual<f64, 3>>,
        Vec<Dual<f64, 3>>,
        Vec<Dual<f64, 3>>,
    ) {
        let months = 60_usize;
        let earned: Vec<f64> = (0..months)
            .map(|m| 0.0032 + 0.0004 * ((m as f64) * 0.19).sin())
            .collect();
        let discount: Vec<f64> = (0..months / 12)
            .map(|y| 0.036 + 0.0025 * (y as f64))
            .collect();
        let ncf: Vec<f64> = (0..months)
            .map(|m| {
                if m < 18 {
                    12_500.0 - 9_000.0 * ((m as f64) / 18.0)
                } else {
                    -18_000.0 - 400.0 * ((m - 18) as f64)
                }
            })
            .collect();
        let ncf_d = ncf
            .iter()
            .map(|&v| Dual {
                val: v,
                d: [v, 0.0, 0.0],
            })
            .collect();
        let earned_d = earned
            .iter()
            .map(|&e| Dual {
                val: e,
                d: [0.0, 1.0, 0.0],
            })
            .collect();
        let discount_d = discount
            .iter()
            .map(|&d| Dual {
                val: d,
                d: [0.0, 0.0, 1.0],
            })
            .collect();
        (ncf, earned, discount, ncf_d, earned_d, discount_d)
    }

    #[test]
    fn gpvad_primal_bits_match_pre_refactor_pin() {
        let (ncf, earned, discount, ncf_d, earned_d, discount_d) = gpvad_pin_fixture();

        // Pre-refactor bit pins captured before genericizing over DualScalar (T-201).
        let cases = [
            (
                RegulatoryBasis::Vm20,
                CashFlowTiming::BeginningOfMonth,
                0x4121_3e65_ffa2_8cef_u64,
                0x4128_df85_ffa2_8cef_u64,
            ),
            (
                RegulatoryBasis::Vm20,
                CashFlowTiming::EndOfMonth,
                0x4121_2ad2_bfd2_00dd_u64,
                0x4128_cbf2_bfd2_00dd_u64,
            ),
            (
                RegulatoryBasis::Vm21,
                CashFlowTiming::BeginningOfMonth,
                0x4121_3e65_ffa2_8cef_u64,
                0x4128_9d1d_ffa2_8cef_u64,
            ),
            (
                RegulatoryBasis::Vm21,
                CashFlowTiming::EndOfMonth,
                0x4121_2ad2_bfd2_00dd_u64,
                0x4128_898a_bfd2_00dd_u64,
            ),
        ];

        for (basis, timing, exp_gpvad, exp_res) in cases {
            let inp = ScenarioReserveInputs {
                basis,
                timing,
                starting_assets: 250_000.0,
                allocated_pimr: 8_500.0,
                cash_surrender_value: 200_000.0,
                earned_rate_monthly: &earned,
                discount_rate_annual: &discount,
            };
            let r = gpvad_scenario_reserve(&ncf, &inp);
            assert_eq!(
                r.gpvad.to_bits(),
                exp_gpvad,
                "{basis:?}/{timing:?} primal gpvad"
            );
            assert_eq!(
                r.reserve.to_bits(),
                exp_res,
                "{basis:?}/{timing:?} primal reserve"
            );
            assert_eq!(r.binding_point.month, 60);
            assert!(!r.floored_at_csv);

            let rd = gpvad_scenario_reserve_generic(
                &ncf_d,
                &ScenarioReserveInputsGeneric {
                    basis,
                    timing,
                    starting_assets: Dual::constant(250_000.0),
                    allocated_pimr: Dual::constant(8_500.0),
                    cash_surrender_value: Dual::constant(200_000.0),
                    earned_rate_monthly: &earned_d,
                    discount_rate_annual: &discount_d,
                },
            );
            assert_eq!(
                rd.gpvad.val.to_bits(),
                exp_gpvad,
                "{basis:?}/{timing:?} dual gpvad"
            );
            assert_eq!(
                rd.reserve.val.to_bits(),
                exp_res,
                "{basis:?}/{timing:?} dual reserve"
            );
            assert!(!rd.binding_tie);
        }

        let vals = [
            120_000.5,
            450_000.25,
            310_000.75,
            590_000.125,
            220_000.0,
            510_000.5,
        ];
        let cte = aggregate_cte(&vals, 0.70);
        assert_eq!(cte.cte.to_bits(), 0x4120_c8e0_a000_0000_u64);
        assert_eq!(cte.tail_start, 4);

        let dual_vals: Vec<Dual<f64, 3>> = vals.iter().copied().map(Dual::constant).collect();
        let cte_d = aggregate_cte_dual(&dual_vals, 0.70);
        assert_eq!(cte_d.cte.val.to_bits(), 0x4120_c8e0_a000_0000_u64);
        assert_eq!(cte_d.tail_start, 4);
        assert!(!cte_d.boundary_tie);
    }

    #[test]
    fn gpvad_dual_and_host_discount_only_rho_match_central_fd_to_1e_9() {
        let (ncf, earned, discount, ncf_d, earned_d, discount_d) = gpvad_pin_fixture();

        let h = 1e-6_f64;
        for (basis, timing) in [
            (RegulatoryBasis::Vm20, CashFlowTiming::BeginningOfMonth),
            (RegulatoryBasis::Vm20, CashFlowTiming::EndOfMonth),
            (RegulatoryBasis::Vm21, CashFlowTiming::BeginningOfMonth),
            (RegulatoryBasis::Vm21, CashFlowTiming::EndOfMonth),
        ] {
            let rd = gpvad_scenario_reserve_generic(
                &ncf_d,
                &ScenarioReserveInputsGeneric {
                    basis,
                    timing,
                    starting_assets: Dual::constant(250_000.0),
                    allocated_pimr: Dual::constant(8_500.0),
                    cash_surrender_value: Dual::constant(200_000.0),
                    earned_rate_monthly: &earned_d,
                    discount_rate_annual: &discount_d,
                },
            );

            // Lane 0: NCF multiplicative scale.
            let ncf_p: Vec<f64> = ncf.iter().map(|&v| v * (1.0 + h)).collect();
            let ncf_m: Vec<f64> = ncf.iter().map(|&v| v * (1.0 - h)).collect();
            let base_inp = ScenarioReserveInputs {
                basis,
                timing,
                starting_assets: 250_000.0,
                allocated_pimr: 8_500.0,
                cash_surrender_value: 200_000.0,
                earned_rate_monthly: &earned,
                discount_rate_annual: &discount,
            };
            let fd_ncf = (gpvad_scenario_reserve(&ncf_p, &base_inp).reserve
                - gpvad_scenario_reserve(&ncf_m, &base_inp).reserve)
                / (2.0 * h);
            assert!(
                (rd.reserve.d[0] - fd_ncf).abs() <= 1e-9 * fd_ncf.abs().max(1.0),
                "{basis:?}/{timing:?} NCF lane: ad={} vs fd={fd_ncf}",
                rd.reserve.d[0]
            );

            // Lane 1: monthly earned rate parallel shift. Use a smaller step
            // than the annual-rate `h` because `earned_rate_monthly` compounds
            // across 60 months (O(m^2 * h^2) central-FD truncation).
            let h_m = 1e-7_f64;
            let earn_p: Vec<f64> = earned.iter().map(|&e| e + h_m).collect();
            let earn_m: Vec<f64> = earned.iter().map(|&e| e - h_m).collect();
            let fd_earn = (gpvad_scenario_reserve(
                &ncf,
                &ScenarioReserveInputs {
                    earned_rate_monthly: &earn_p,
                    ..base_inp
                },
            )
            .reserve
                - gpvad_scenario_reserve(
                    &ncf,
                    &ScenarioReserveInputs {
                        earned_rate_monthly: &earn_m,
                        ..base_inp
                    },
                )
                .reserve)
                / (2.0 * h_m);
            assert!(
                (rd.reserve.d[1] - fd_earn).abs() <= 1e-9 * fd_earn.abs().max(1.0),
                "{basis:?}/{timing:?} earned lane: ad={} vs fd={fd_earn}",
                rd.reserve.d[1]
            );

            // Lane 2: annual discount rate parallel shift + host-only DiscountOnlyRho.
            let disc_p: Vec<f64> = discount.iter().map(|&d| d + h).collect();
            let disc_m: Vec<f64> = discount.iter().map(|&d| d - h).collect();
            let fd_disc = (gpvad_scenario_reserve(
                &ncf,
                &ScenarioReserveInputs {
                    discount_rate_annual: &disc_p,
                    ..base_inp
                },
            )
            .reserve
                - gpvad_scenario_reserve(
                    &ncf,
                    &ScenarioReserveInputs {
                        discount_rate_annual: &disc_m,
                        ..base_inp
                    },
                )
                .reserve)
                / (2.0 * h);
            assert!(
                (rd.reserve.d[2] - fd_disc).abs() <= 1e-9 * fd_disc.abs().max(1.0),
                "{basis:?}/{timing:?} disc lane: ad={} vs fd={fd_disc}",
                rd.reserve.d[2]
            );

            let host_rho = gpvad_discount_only_rho_scenario(&ncf, &base_inp, 1.05);
            assert!(
                (host_rho.reserve.d[0] - 1.05 * fd_disc).abs() <= 1e-9 * fd_disc.abs().max(1.0),
                "{basis:?}/{timing:?} host DiscountOnlyRho: ad={} vs 1.05*fd={}",
                host_rho.reserve.d[0],
                1.05 * fd_disc
            );
        }

        // VM-21 CSV floor binding zeroes all tangents cleanly.
        let floored = gpvad_scenario_reserve_generic(
            &ncf_d,
            &ScenarioReserveInputsGeneric {
                basis: RegulatoryBasis::Vm21,
                timing: CashFlowTiming::BeginningOfMonth,
                starting_assets: Dual::constant(250_000.0),
                allocated_pimr: Dual::constant(8_500.0),
                cash_surrender_value: Dual::constant(5_000_000.0),
                earned_rate_monthly: &earned_d,
                discount_rate_annual: &discount_d,
            },
        );
        assert!(floored.floored_at_csv);
        assert_eq!(floored.reserve.d, [0.0, 0.0, 0.0]);

        // Block-level host DiscountOnlyRho CTE matches central FD to < 1e-9 & detects ties.
        let ncf_s: Vec<Vec<f64>> = (0..6)
            .map(|s| ncf.iter().map(|&v| v * (0.8 + 0.12 * s as f64)).collect())
            .collect();
        let ncf_refs: Vec<&[f64]> = ncf_s.iter().map(Vec::as_slice).collect();
        let earn_refs: Vec<&[f64]> = vec![earned.as_slice(); 6];
        let disc_refs: Vec<&[f64]> = vec![discount.as_slice(); 6];
        let (cte_rho, _binding_ties) = gpvad_discount_only_rho_cte(
            &ncf_refs,
            &earn_refs,
            &disc_refs,
            RegulatoryBasis::Vm20,
            CashFlowTiming::BeginningOfMonth,
            250_000.0,
            0.0,
            0.0,
            1.05,
            0.70,
        )
        .expect("matching lengths must succeed");
        // Mismatched scenario counts must fail loudly instead of silently truncating.
        let mismatch_err = gpvad_discount_only_rho_cte(
            &ncf_refs,
            &earn_refs[..5],
            &disc_refs,
            RegulatoryBasis::Vm20,
            CashFlowTiming::BeginningOfMonth,
            250_000.0,
            0.0,
            0.0,
            1.05,
            0.70,
        )
        .expect_err("mismatched scenario slice lengths must fail loudly");
        assert!(mismatch_err.contains("scenario count mismatch"));
        let disc_p_105: Vec<f64> = discount.iter().map(|&d| d + 1.05 * h).collect();
        let disc_m_105: Vec<f64> = discount.iter().map(|&d| d - 1.05 * h).collect();
        let eval_cte = |d_slice: &[f64]| {
            let rs: Vec<f64> = ncf_refs
                .iter()
                .map(|c| {
                    gpvad_scenario_reserve(
                        c,
                        &ScenarioReserveInputs {
                            basis: RegulatoryBasis::Vm20,
                            timing: CashFlowTiming::BeginningOfMonth,
                            starting_assets: 250_000.0,
                            allocated_pimr: 0.0,
                            cash_surrender_value: 0.0,
                            earned_rate_monthly: &earned,
                            discount_rate_annual: d_slice,
                        },
                    )
                    .reserve
                })
                .collect();
            aggregate_cte(&rs, 0.70).cte
        };
        let fd_cte_rho = (eval_cte(&disc_p_105) - eval_cte(&disc_m_105)) / (2.0 * h);
        assert!(
            (cte_rho.cte.d[0] - fd_cte_rho).abs() <= 1e-9 * fd_cte_rho.abs().max(1.0),
            "block DiscountOnlyRho CTE: ad={} vs fd={fd_cte_rho}",
            cte_rho.cte.d[0]
        );
        assert!(!cte_rho.boundary_tie);

        // CTE cutoff boundary tie detection.
        let tied: [Dual<f64, 1>; 4] = [
            Dual::constant(10.0),
            Dual::constant(20.0),
            Dual::constant(20.0),
            Dual::constant(30.0),
        ];
        assert!(aggregate_cte_dual(&tied, 0.50).boundary_tie);
    }
}
