//! Deterministic Interest Rate Scenario Analysis (DIRSA).
//!
//! Constructs and applies tenor-indexed shocks to treasury yield curves.
//! DIRSA scenarios are mechanically just `GeneratedScenario` instances —
//! they flow through the same ALM pipeline as AIRG and CIR scenarios — but
//! their rate paths are deterministic functions of a baseline curve plus a
//! named shock rather than realizations of a stochastic process.
//!
//! # Two operations
//!
//! The same low-level primitive (shift a yield curve by a per-tenor shock
//! map) is exposed two ways depending on the use case:
//!
//! 1. **Modifier**: [`TreasuryRateShock::apply`] mutates an existing
//!    `Vec<GeneratedScenario>` in place. Used by sensitivity analysis where
//!    you want to hold scenario dispersion constant and isolate the rate
//!    effect — e.g., a sensitivity tornado that re-projects the same 11
//!    AIRG paths with every rate shifted by +100 bp.
//!
//! 2. **Source**: [`DirsaScenarioSet::generate`] produces a fresh
//!    `Vec<GeneratedScenario>` from a baseline curve and a list of shocks,
//!    one scenario per shock. Used for pure deterministic stress testing
//!    where the scenario set IS the shock catalog (Schedule D Part 6,
//!    EVE/NII shocks, IRO testing, etc.).
//!
//! # Shock construction
//!
//! Shocks are stored as additive shifts in decimal rate units, keyed by
//! tenor in months. Convenience constructors are provided for the common
//! cases:
//!
//! - [`TreasuryRateShock::parallel`] — same shift across every tenor
//! - [`TreasuryRateShock::key_rate`] — single-tenor key rate shock
//!
//! Custom curve-shape shocks (steepeners, flatteners, butterflies) are
//! built directly via the `shifts` field — no constructor required.
//!
//! # Scope
//!
//! DIRSA shocks affect the treasury yield curve only. Credit spreads and
//! equity returns are passed through unchanged. The 100 bp parallel
//! convention used here is a sensitivity / stress test, not a duration
//! measurement — duration linearization holds for small shocks (1 bp,
//! 25 bp), and at 100 bp convexity matters.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::asset_class::AssetClass;
use super::generator::{DerivedKey, GeneratedMonth, GeneratedScenario};

/// A deterministic shift to a treasury yield curve.
///
/// Shifts are additive in decimal rate units (a 100 bp parallel shock has
/// every tenor's `shifts` value equal to `0.01`). Tenors not present in
/// the `shifts` map are left unchanged when the shock is applied.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreasuryRateShock {
    /// Human-readable label, surfaced in progress events and result metadata.
    /// Examples: "parallel +100 bp", "10Y KRD +25 bp", "steepener 50/-50".
    pub label: String,

    /// Additive shift per tenor, in decimal rate units, keyed by tenor in months.
    /// Empty map = no-op.
    pub shifts: BTreeMap<u32, f64>,
}

impl TreasuryRateShock {
    /// Parallel shift: every tenor in `tenors` is shifted by the same amount.
    ///
    /// `bp` is in basis points (positive or negative). 100 bp = 0.01 in
    /// decimal rate units.
    pub fn parallel<S: Into<String>>(label: S, bp: f64, tenors: &[u32]) -> Self {
        let delta = bp / 10_000.0;
        let shifts = tenors.iter().map(|&t| (t, delta)).collect();
        Self {
            label: label.into(),
            shifts,
        }
    }

    /// Single-tenor key rate shock — only the named tenor is shifted.
    ///
    /// The remaining tenors are unchanged in the shock map; downstream
    /// curve interpolation handles the resulting localized bend.
    pub fn key_rate<S: Into<String>>(label: S, tenor_months: u32, bp: f64) -> Self {
        let mut shifts = BTreeMap::new();
        shifts.insert(tenor_months, bp / 10_000.0);
        Self {
            label: label.into(),
            shifts,
        }
    }

    /// True when the shock is empty or every shift is zero.
    pub fn is_noop(&self) -> bool {
        self.shifts.is_empty() || self.shifts.values().all(|&d| d == 0.0)
    }

    /// Additive shift for `tenor` in decimal rate units (`0.0` if absent).
    pub fn delta_for_tenor(&self, tenor: u32) -> f64 {
        self.shifts.get(&tenor).copied().unwrap_or(0.0)
    }

    /// Additive shift extrapolated flat to tenor 0 (short rate).
    ///
    /// Assumes `yield_curve` is sorted ascending by tenor (the workspace
    /// invariant); returns the shift at `yield_curve[0].0` if present, or
    /// `0.0` when the curve is empty or the shortest tenor is unshifted.
    pub fn short_rate_delta(&self, yield_curve: &[(u32, f64)]) -> f64 {
        yield_curve
            .first()
            .and_then(|&(shortest, _)| self.shifts.get(&shortest).copied())
            .unwrap_or(0.0)
    }

    /// Apply the shock to a single month's yield curve in place.
    ///
    /// Each `(tenor, rate)` pair in `month.yield_curve` whose tenor matches
    /// a key in `shifts` has its rate adjusted by the corresponding delta.
    /// Tenors not in the map are unchanged. `month.risk_free_rate` shifts
    /// additively by [`Self::short_rate_delta`] (flat extrapolation below the
    /// shortest tenor), preserving any spread between the instantaneous short
    /// rate and the shortest finite-tenor yield on CIR/GOES paths.
    fn apply_to_month(&self, month: &mut GeneratedMonth) {
        let short_delta = self.short_rate_delta(&month.yield_curve);
        for (tenor, rate) in month.yield_curve.iter_mut() {
            if let Some(&delta) = self.shifts.get(tenor) {
                *rate += delta;
            }
        }
        if short_delta != 0.0 {
            month.risk_free_rate += short_delta;
        }
    }

    /// Apply the shock to every month of every scenario in the slice.
    ///
    /// This is the modifier form: the caller already has a scenario set
    /// (typically from AIRG or CIR), and the shock is layered on top.
    pub fn apply(&self, scenarios: &mut [GeneratedScenario]) {
        for scenario in scenarios.iter_mut() {
            for month in scenario.months.iter_mut() {
                self.apply_to_month(month);
            }
        }
    }
}

/// A deterministic interest rate scenario set built from a baseline curve
/// and a list of shocks. Generates one `GeneratedScenario` per shock.
///
/// This is the source form of DIRSA: instead of layering shocks on top of
/// existing AIRG/CIR scenarios, the scenario set IS a list of named shocks
/// applied to a single baseline curve. Each generated scenario holds its
/// shocked baseline curve constant for the entire projection horizon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirsaScenarioSet {
    /// Baseline tenor structure: `(tenor_months, annualized rate)` pairs.
    /// Held constant across every month of every generated scenario.
    pub baseline_curve: Vec<(u32, f64)>,

    /// One scenario will be generated per shock, in order. Each scenario's
    /// `scenario_index` matches its position in this list.
    pub shocks: Vec<TreasuryRateShock>,

    /// Number of months in the projection horizon.
    pub projection_months: u32,
}

impl DirsaScenarioSet {
    /// Construct a DIRSA scenario set, sorting the baseline by tenor.
    pub fn new(
        baseline_curve: Vec<(u32, f64)>,
        shocks: Vec<TreasuryRateShock>,
        projection_months: u32,
    ) -> Self {
        let mut baseline = baseline_curve;
        baseline.sort_by_key(|&(t, _)| t);
        Self {
            baseline_curve: baseline,
            shocks,
            projection_months,
        }
    }

    /// Generate one `GeneratedScenario` per shock.
    ///
    /// Each scenario's months share the same shocked baseline yield curve,
    /// `credit_spread` is zero (DIRSA is treasury-only), `equity_return` is
    /// `None`, and `factor_values` are zero (this is a deterministic source,
    /// not a stochastic one).
    pub fn generate(&self) -> Vec<GeneratedScenario> {
        self.shocks
            .iter()
            .enumerate()
            .map(|(idx, shock)| self.build_scenario(idx as u32, shock))
            .collect()
    }

    fn shocked_baseline(&self, shock: &TreasuryRateShock) -> (f64, Vec<(u32, f64)>) {
        let baseline_short = self.baseline_curve.first().map(|&(_, r)| r).unwrap_or(0.0);
        let short_delta = shock.short_rate_delta(&self.baseline_curve);
        let shocked_short = if short_delta != 0.0 {
            baseline_short + short_delta
        } else {
            baseline_short
        };
        let shocked_curve = self
            .baseline_curve
            .iter()
            .map(|&(t, r)| {
                let rate = if let Some(&delta) = shock.shifts.get(&t) {
                    r + delta
                } else {
                    r
                };
                (t, rate)
            })
            .collect();
        (shocked_short, shocked_curve)
    }

    /// Build a zero-per-month-clone view container storing one shocked curve
    /// per shock and broadcasting it across `0..projection_months`.
    pub fn views(&self) -> DirsaScenarioViews {
        let curves = self
            .shocks
            .iter()
            .map(|shock| self.shocked_baseline(shock))
            .collect();
        DirsaScenarioViews {
            projection_months: self.projection_months,
            curves,
        }
    }

    fn build_scenario(&self, scenario_index: u32, shock: &TreasuryRateShock) -> GeneratedScenario {
        let (shocked_short, shocked_curve) = self.shocked_baseline(shock);

        let mut months = Vec::with_capacity(self.projection_months as usize);
        for m in 0..self.projection_months {
            months.push(GeneratedMonth {
                month: m,
                risk_free_rate: shocked_short,
                credit_spread: 0.0,
                yield_curve: shocked_curve.clone(),
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            });
        }

        GeneratedScenario {
            scenario_index,
            months,
        }
    }
}

/// Zero-per-month-clone view container for a [`DirsaScenarioSet`].
///
/// Stores one `(shocked_short_rate, shocked_curve)` per shock and broadcasts
/// it across `0..projection_months` via [`ScenarioView::ConstantCurve`].
#[derive(Debug, Clone)]
pub struct DirsaScenarioViews {
    projection_months: u32,
    curves: Vec<(f64, Vec<(u32, f64)>)>,
}

impl DirsaScenarioViews {
    /// Number of scenarios (one per shock).
    pub fn len(&self) -> usize {
        self.curves.len()
    }

    /// True when no shocks were configured.
    pub fn is_empty(&self) -> bool {
        self.curves.is_empty()
    }

    /// Borrow scenario `idx` as a constant-curve [`ScenarioView`].
    pub fn get(&self, idx: usize) -> Option<ScenarioView<'_>> {
        let (risk_free_rate, yield_curve) = self.curves.get(idx)?;
        Some(ScenarioView::ConstantCurve {
            scenario_index: idx as u32,
            projection_months: self.projection_months,
            risk_free_rate: *risk_free_rate,
            yield_curve: yield_curve.as_slice(),
        })
    }

    /// Iterate over all scenario views in shock order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = ScenarioView<'_>> + '_ {
        (0..self.len()).map(|i| self.get(i).expect("index within curves.len()"))
    }

    /// Explicitly materialize all views into owned [`GeneratedScenario`]s.
    pub fn to_owned_scenarios(&self) -> Vec<GeneratedScenario> {
        self.iter().map(|v| v.to_owned_scenario()).collect()
    }
}

/// Lightweight, non-mutating view of a [`GeneratedScenario`] with an additive
/// [`TreasuryRateShock`] layered on top lazily.
///
/// Borrows the base scenario without cloning any months or curves; holds the
/// shock either borrowed (zero allocation) or owned (`Cow::Owned`, ~100 bytes
/// for a typical 6-tenor shock).
#[derive(Debug, Clone)]
pub struct ShockedScenario<'a> {
    base: &'a GeneratedScenario,
    shock: Cow<'a, TreasuryRateShock>,
}

impl<'a> ShockedScenario<'a> {
    /// Borrow both the base scenario and the shock (zero allocation).
    pub fn new(base: &'a GeneratedScenario, shock: &'a TreasuryRateShock) -> Self {
        Self {
            base,
            shock: Cow::Borrowed(shock),
        }
    }

    /// Borrow the base scenario while owning a freshly constructed shock.
    pub fn with_owned_shock(base: &'a GeneratedScenario, shock: TreasuryRateShock) -> Self {
        Self {
            base,
            shock: Cow::Owned(shock),
        }
    }

    /// The underlying unshocked scenario.
    pub fn base(&self) -> &'a GeneratedScenario {
        self.base
    }

    /// The additive rate shock layered onto [`Self::base`].
    pub fn shock(&self) -> &TreasuryRateShock {
        self.shock.as_ref()
    }

    /// Cheap `Copy` view for passing into projection and discount helpers.
    pub fn as_view(&self) -> ScenarioView<'_> {
        ScenarioView::Shocked {
            scenario_index: self.base.scenario_index,
            base: self.base,
            shock: self.shock.as_ref(),
        }
    }

    /// Explicitly materialize into an owned [`GeneratedScenario`].
    pub fn to_owned_scenario(&self) -> GeneratedScenario {
        self.as_view().to_owned_scenario()
    }
}

/// One owned baseline scenario plus a list of shocks, exposing `1 + shocks.len()`
/// [`ScenarioView`]s (member `0` = unshocked baseline; members `1..=N` = lazily
/// shocked) with zero [`GeneratedScenario`] clones.
#[derive(Debug, Clone)]
pub struct ShockedScenarioSet {
    baseline: GeneratedScenario,
    shocks: Vec<TreasuryRateShock>,
}

impl ShockedScenarioSet {
    /// Construct a set from a baseline scenario and shocks.
    ///
    /// Normalizes the stored baseline's `scenario_index` to `0` so member `i`
    /// reports `scenario_index == i as u32` across `0..=shocks.len()`.
    pub fn new(mut baseline: GeneratedScenario, shocks: Vec<TreasuryRateShock>) -> Self {
        baseline.scenario_index = 0;
        Self { baseline, shocks }
    }

    /// Total number of scenarios (`1 + shocks.len()`).
    pub fn len(&self) -> usize {
        1 + self.shocks.len()
    }

    /// Always `false` since the unshocked baseline is always present.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// The unshocked baseline scenario (member 0).
    pub fn baseline(&self) -> &GeneratedScenario {
        &self.baseline
    }

    /// The shocks applied to members `1..=N`.
    pub fn shocks(&self) -> &[TreasuryRateShock] {
        &self.shocks
    }

    /// Borrow member `idx` (`0` = baseline, `1..=N` = baseline + `shocks[idx - 1]`).
    pub fn get(&self, idx: usize) -> Option<ScenarioView<'_>> {
        if idx == 0 {
            Some(ScenarioView::Base(&self.baseline))
        } else {
            let shock = self.shocks.get(idx - 1)?;
            Some(ScenarioView::Shocked {
                scenario_index: idx as u32,
                base: &self.baseline,
                shock,
            })
        }
    }

    /// Iterate over all `1 + shocks.len()` scenario views in index order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = ScenarioView<'_>> + '_ {
        (0..self.len()).map(|i| self.get(i).expect("index within 1 + shocks.len()"))
    }

    /// Explicitly materialize all members into owned [`GeneratedScenario`]s.
    pub fn to_owned_scenarios(&self) -> Vec<GeneratedScenario> {
        self.iter().map(|v| v.to_owned_scenario()).collect()
    }
}

/// Read-only, `Copy` view over an economic scenario path.
#[derive(Debug, Clone, Copy)]
pub enum ScenarioView<'a> {
    /// Unshocked borrowed scenario (zero overhead).
    Base(&'a GeneratedScenario),
    /// Lazily shocked borrowed scenario (zero [`GeneratedScenario`] clone).
    Shocked {
        scenario_index: u32,
        base: &'a GeneratedScenario,
        shock: &'a TreasuryRateShock,
    },
    /// Constant-curve broadcast across `0..projection_months` (DIRSA source).
    ConstantCurve {
        scenario_index: u32,
        projection_months: u32,
        risk_free_rate: f64,
        yield_curve: &'a [(u32, f64)],
    },
}

impl<'a> From<&'a GeneratedScenario> for ScenarioView<'a> {
    fn from(scenario: &'a GeneratedScenario) -> Self {
        Self::Base(scenario)
    }
}

impl<'a> From<&'a ShockedScenario<'_>> for ScenarioView<'a> {
    fn from(shocked: &'a ShockedScenario<'_>) -> Self {
        shocked.as_view()
    }
}

impl<'a> ScenarioView<'a> {
    /// Scenario index (0-based).
    pub fn scenario_index(&self) -> u32 {
        match *self {
            Self::Base(s) => s.scenario_index,
            Self::Shocked { scenario_index, .. } | Self::ConstantCurve { scenario_index, .. } => {
                scenario_index
            }
        }
    }

    /// Number of months in the scenario path.
    pub fn len(&self) -> usize {
        match *self {
            Self::Base(s) | Self::Shocked { base: s, .. } => s.months.len(),
            Self::ConstantCurve {
                projection_months, ..
            } => projection_months as usize,
        }
    }

    /// True when the scenario has zero months.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// View of month at position `index`.
    pub fn month(&self, index: usize) -> Option<MonthView<'a>> {
        match *self {
            Self::Base(s) => s.months.get(index).map(MonthView::Base),
            Self::Shocked { base, shock, .. } => base
                .months
                .get(index)
                .map(|m| MonthView::Shocked { base: m, shock }),
            Self::ConstantCurve {
                projection_months,
                risk_free_rate,
                yield_curve,
                ..
            } => (index < projection_months as usize).then_some(MonthView::ConstantCurve {
                month: index as u32,
                risk_free_rate,
                yield_curve,
            }),
        }
    }

    /// View of the first month (month 0), if any.
    pub fn first_month(&self) -> Option<MonthView<'a>> {
        self.month(0)
    }

    /// Iterate over all months in order with zero heap allocation.
    pub fn months(&self) -> impl ExactSizeIterator<Item = MonthView<'a>> + 'a {
        let view = *self;
        (0..view.len()).map(move |i| view.month(i).expect("index within view.len()"))
    }

    /// Underlying [`GeneratedScenario`] when backed by one (`Base` or `Shocked`).
    ///
    /// Useful for consumers that read only treasury-shock-invariant fields
    /// (such as equity returns or asset-class returns).
    pub fn base_scenario(&self) -> Option<&'a GeneratedScenario> {
        match *self {
            Self::Base(s) | Self::Shocked { base: s, .. } => Some(s),
            Self::ConstantCurve { .. } => None,
        }
    }

    /// Explicitly materialize this view into an owned [`GeneratedScenario`].
    pub fn to_owned_scenario(&self) -> GeneratedScenario {
        GeneratedScenario {
            scenario_index: self.scenario_index(),
            months: self.months().map(|m| m.to_owned_month()).collect(),
        }
    }
}

/// Read-only, `Copy` view over one month of an economic scenario.
#[derive(Debug, Clone, Copy)]
pub enum MonthView<'a> {
    /// Unshocked borrowed month.
    Base(&'a GeneratedMonth),
    /// Lazily shocked borrowed month.
    Shocked {
        base: &'a GeneratedMonth,
        shock: &'a TreasuryRateShock,
    },
    /// Constant-curve month broadcast from a [`DirsaScenarioViews`].
    ConstantCurve {
        month: u32,
        risk_free_rate: f64,
        yield_curve: &'a [(u32, f64)],
    },
}

impl<'a> MonthView<'a> {
    /// Month index (0-based).
    pub fn month(&self) -> u32 {
        match *self {
            Self::Base(m) | Self::Shocked { base: m, .. } => m.month,
            Self::ConstantCurve { month, .. } => month,
        }
    }

    /// Annualized short rate, with any applicable shock applied lazily.
    pub fn risk_free_rate(&self) -> f64 {
        match *self {
            Self::Base(m) => m.risk_free_rate,
            Self::Shocked { base, shock } => {
                let d = shock.short_rate_delta(&base.yield_curve);
                if d != 0.0 {
                    base.risk_free_rate + d
                } else {
                    base.risk_free_rate
                }
            }
            Self::ConstantCurve { risk_free_rate, .. } => risk_free_rate,
        }
    }

    /// Credit spread (untouched by treasury rate shocks).
    pub fn credit_spread(&self) -> f64 {
        match *self {
            Self::Base(m) | Self::Shocked { base: m, .. } => m.credit_spread,
            Self::ConstantCurve { .. } => 0.0,
        }
    }

    /// Number of tenor nodes in this month's yield curve.
    pub fn yield_curve_len(&self) -> usize {
        match *self {
            Self::Base(m) | Self::Shocked { base: m, .. } => m.yield_curve.len(),
            Self::ConstantCurve { yield_curve, .. } => yield_curve.len(),
        }
    }

    /// O(1) indexed access to `(tenor_months, rate)` with lazy shock application.
    pub fn yield_curve_point(&self, idx: usize) -> Option<(u32, f64)> {
        match *self {
            Self::Base(m) => m.yield_curve.get(idx).copied(),
            Self::Shocked { base, shock } => base.yield_curve.get(idx).map(|&(t, r)| {
                let rate = if let Some(&delta) = shock.shifts.get(&t) {
                    r + delta
                } else {
                    r
                };
                (t, rate)
            }),
            Self::ConstantCurve { yield_curve, .. } => yield_curve.get(idx).copied(),
        }
    }

    /// Zero-allocation lazy iterator over `(tenor_months, rate)` pairs.
    pub fn yield_curve_iter(&self) -> impl ExactSizeIterator<Item = (u32, f64)> + 'a {
        let view = *self;
        (0..view.yield_curve_len()).map(move |i| {
            view.yield_curve_point(i)
                .expect("index within yield_curve_len()")
        })
    }

    /// Borrow the yield curve slice when unshocked (`Base` / `ConstantCurve`)
    /// with zero allocation, or materialize a single month's `Vec` when `Shocked`.
    pub fn yield_curve_cow(&self) -> Cow<'a, [(u32, f64)]> {
        match *self {
            Self::Base(m) => Cow::Borrowed(m.yield_curve.as_slice()),
            Self::ConstantCurve { yield_curve, .. } => Cow::Borrowed(yield_curve),
            Self::Shocked { .. } => Cow::Owned(self.yield_curve_vec()),
        }
    }

    /// Materialize this month's `(tenor_months, rate)` yield curve as a `Vec`.
    pub fn yield_curve_vec(&self) -> Vec<(u32, f64)> {
        self.yield_curve_iter().collect()
    }

    /// Linear-interpolate the annual rate at `tenor` (months) from this month's
    /// sorted yield curve, clamping flat outside the endpoints, with zero heap
    /// allocation.
    pub fn interp_yield_at(&self, tenor: u32) -> f64 {
        crate::interest::interpolate_linear_indexed(
            self.yield_curve_len(),
            |i| {
                let (t, r) = self.yield_curve_point(i).expect("index within len");
                (t as f64, r)
            },
            tenor as f64,
        )
        .unwrap_or(0.0)
    }

    /// Monthly equity total return (untouched by treasury shocks).
    pub fn equity_return(&self) -> Option<f64> {
        match *self {
            Self::Base(m) | Self::Shocked { base: m, .. } => m.equity_return,
            Self::ConstantCurve { .. } => None,
        }
    }

    /// Per-asset-class monthly returns (untouched by treasury shocks).
    pub fn asset_class_returns(&self) -> Option<&'a [(AssetClass, f64)]> {
        match *self {
            Self::Base(m) | Self::Shocked { base: m, .. } => m.asset_class_returns.as_deref(),
            Self::ConstantCurve { .. } => None,
        }
    }

    /// Raw CIR factor values (untouched by treasury shocks).
    pub fn factor_values(&self) -> [f64; 3] {
        match *self {
            Self::Base(m) | Self::Shocked { base: m, .. } => m.factor_values,
            Self::ConstantCurve { .. } => [0.0; 3],
        }
    }

    /// Scenario-derived assumption values (untouched by treasury shocks).
    pub fn derived(&self) -> &'a [(DerivedKey, f64)] {
        match *self {
            Self::Base(m) | Self::Shocked { base: m, .. } => m.derived.as_slice(),
            Self::ConstantCurve { .. } => &[],
        }
    }

    /// Explicitly materialize this month view into an owned [`GeneratedMonth`].
    pub fn to_owned_month(&self) -> GeneratedMonth {
        GeneratedMonth {
            month: self.month(),
            risk_free_rate: self.risk_free_rate(),
            credit_spread: self.credit_spread(),
            yield_curve: self.yield_curve_vec(),
            equity_return: self.equity_return(),
            asset_class_returns: self.asset_class_returns().map(|s| s.to_vec()),
            factor_values: self.factor_values(),
            derived: self.derived().to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 12/31/2025 treasury curve, mirroring `YieldCurve::treasury_20251231`
    /// in `insurance-core/src/alm/yield_curve.rs`.
    fn baseline_treasury() -> Vec<(u32, f64)> {
        vec![
            (3, 0.0357),
            (12, 0.0331),
            (24, 0.03475),
            (60, 0.03677),
            (120, 0.04163),
            (360, 0.0475),
        ]
    }

    fn make_month(yield_curve: Vec<(u32, f64)>) -> GeneratedMonth {
        let risk_free = yield_curve.first().map(|&(_, r)| r).unwrap_or(0.0);
        GeneratedMonth {
            month: 0,
            risk_free_rate: risk_free,
            credit_spread: 0.01,
            yield_curve,
            equity_return: None,
            asset_class_returns: None,
            factor_values: [0.0; 3],
            derived: Vec::new(),
        }
    }

    #[test]
    fn parallel_constructor_uses_basis_points() {
        let tenors = [3, 12, 60];
        let shock = TreasuryRateShock::parallel("test", 100.0, &tenors);
        assert_eq!(shock.shifts.len(), 3);
        for &t in &tenors {
            assert!((shock.shifts[&t] - 0.01).abs() < 1e-12);
        }
    }

    #[test]
    fn parallel_constructor_handles_negative_shock() {
        let shock = TreasuryRateShock::parallel("minus 50", -50.0, &[12, 60]);
        for v in shock.shifts.values() {
            assert!((*v - (-0.005)).abs() < 1e-12);
        }
    }

    #[test]
    fn key_rate_constructor_only_shifts_one_tenor() {
        let shock = TreasuryRateShock::key_rate("10y kr", 120, 25.0);
        assert_eq!(shock.shifts.len(), 1);
        assert!((shock.shifts[&120] - 0.0025).abs() < 1e-12);
    }

    #[test]
    fn apply_parallel_shock_shifts_every_tenor() {
        let mut month = make_month(baseline_treasury());
        let original = month.yield_curve.clone();
        let shock = TreasuryRateShock::parallel("plus 100", 100.0, &[3, 12, 24, 60, 120, 360]);
        shock.apply_to_month(&mut month);
        for (i, &(t, r)) in month.yield_curve.iter().enumerate() {
            let (orig_t, orig_r) = original[i];
            assert_eq!(t, orig_t);
            assert!(
                (r - (orig_r + 0.01)).abs() < 1e-12,
                "tenor {t}: expected {} got {}",
                orig_r + 0.01,
                r
            );
        }
    }

    #[test]
    fn apply_re_derives_risk_free_rate_from_shortest_tenor() {
        let mut month = make_month(baseline_treasury());
        // shortest tenor is 3 months at 3.57% — after +100 bp it should be 4.57%
        let shock = TreasuryRateShock::parallel("plus 100", 100.0, &[3, 12, 24, 60, 120, 360]);
        shock.apply_to_month(&mut month);
        assert!((month.risk_free_rate - 0.0457).abs() < 1e-12);
    }

    #[test]
    fn key_rate_shock_leaves_other_tenors_alone() {
        let mut month = make_month(baseline_treasury());
        let original = month.yield_curve.clone();
        let shock = TreasuryRateShock::key_rate("10y +25", 120, 25.0);
        shock.apply_to_month(&mut month);
        for (i, &(t, r)) in month.yield_curve.iter().enumerate() {
            let (_, orig_r) = original[i];
            if t == 120 {
                assert!((r - (orig_r + 0.0025)).abs() < 1e-12);
            } else {
                assert!((r - orig_r).abs() < 1e-12, "tenor {t} should be unchanged");
            }
        }
    }

    #[test]
    fn key_rate_shock_preserves_short_rate_when_long_tenor_shocked() {
        let mut month = make_month(baseline_treasury());
        let shock = TreasuryRateShock::key_rate("10y +25", 120, 25.0);
        shock.apply_to_month(&mut month);
        // 10y was shocked but the 3m short rate didn't move
        assert!((month.risk_free_rate - 0.0357).abs() < 1e-12);
    }

    #[test]
    fn empty_shock_is_noop() {
        let mut month = make_month(baseline_treasury());
        let original = month.yield_curve.clone();
        let shock = TreasuryRateShock::default();
        assert!(shock.is_noop());
        shock.apply_to_month(&mut month);
        assert_eq!(month.yield_curve, original);
        assert!((month.risk_free_rate - 0.0357).abs() < 1e-12);
    }

    #[test]
    fn all_zero_shifts_is_noop() {
        let mut shifts = BTreeMap::new();
        shifts.insert(3, 0.0);
        shifts.insert(120, 0.0);
        let shock = TreasuryRateShock {
            label: "zero".into(),
            shifts,
        };
        assert!(shock.is_noop());
    }

    #[test]
    fn apply_works_across_multiple_scenarios() {
        let m1 = make_month(baseline_treasury());
        let m2 = make_month(baseline_treasury());
        let mut scenarios = vec![
            GeneratedScenario {
                scenario_index: 0,
                months: vec![m1.clone(), m2.clone()],
            },
            GeneratedScenario {
                scenario_index: 1,
                months: vec![m1, m2],
            },
        ];
        let shock = TreasuryRateShock::parallel("plus 50", 50.0, &[3, 12, 24, 60, 120, 360]);
        shock.apply(&mut scenarios);
        for s in &scenarios {
            for m in &s.months {
                let three_month = m.yield_curve.iter().find(|&&(t, _)| t == 3).unwrap().1;
                assert!((three_month - (0.0357 + 0.005)).abs() < 1e-12);
                assert!((m.risk_free_rate - (0.0357 + 0.005)).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn dirsa_scenario_set_generates_one_scenario_per_shock() {
        let parallel_tenors = [3, 12, 24, 60, 120, 360];
        let set = DirsaScenarioSet::new(
            baseline_treasury(),
            vec![
                TreasuryRateShock::parallel("plus 100", 100.0, &parallel_tenors),
                TreasuryRateShock::parallel("minus 100", -100.0, &parallel_tenors),
                TreasuryRateShock::key_rate("10y +25", 120, 25.0),
            ],
            12,
        );

        let scenarios = set.generate();
        assert_eq!(scenarios.len(), 3);
        for scenario in &scenarios {
            assert_eq!(scenario.months.len(), 12);
        }

        // First scenario: parallel +100 → 3m rate is 3.57% + 1.00% = 4.57%
        let first_3m = scenarios[0].months[0]
            .yield_curve
            .iter()
            .find(|&&(t, _)| t == 3)
            .unwrap()
            .1;
        assert!((first_3m - 0.0457).abs() < 1e-12);

        // Second scenario: parallel -100 → 3m rate is 3.57% - 1.00% = 2.57%
        let second_3m = scenarios[1].months[0]
            .yield_curve
            .iter()
            .find(|&&(t, _)| t == 3)
            .unwrap()
            .1;
        assert!((second_3m - 0.0257).abs() < 1e-12);

        // Third scenario: 10y +25 → 3m unchanged, 10y up 25 bp
        let third_3m = scenarios[2].months[0]
            .yield_curve
            .iter()
            .find(|&&(t, _)| t == 3)
            .unwrap()
            .1;
        assert!((third_3m - 0.0357).abs() < 1e-12);
        let third_10y = scenarios[2].months[0]
            .yield_curve
            .iter()
            .find(|&&(t, _)| t == 120)
            .unwrap()
            .1;
        assert!((third_10y - (0.04163 + 0.0025)).abs() < 1e-12);
    }

    #[test]
    fn dirsa_scenarios_have_constant_curve_across_months() {
        let set = DirsaScenarioSet::new(
            baseline_treasury(),
            vec![TreasuryRateShock::parallel(
                "plus 100",
                100.0,
                &[3, 12, 24, 60, 120, 360],
            )],
            6,
        );
        let scenarios = set.generate();
        let first_curve = &scenarios[0].months[0].yield_curve;
        for month in &scenarios[0].months[1..] {
            assert_eq!(&month.yield_curve, first_curve);
        }
    }

    #[test]
    fn dirsa_scenarios_carry_zero_factor_values_and_no_equity() {
        let set = DirsaScenarioSet::new(
            baseline_treasury(),
            vec![TreasuryRateShock::parallel(
                "plus 100",
                100.0,
                &[3, 12, 24, 60, 120, 360],
            )],
            3,
        );
        let scenarios = set.generate();
        for s in &scenarios {
            for m in &s.months {
                assert_eq!(m.factor_values, [0.0; 3]);
                assert!(m.equity_return.is_none());
                assert_eq!(m.credit_spread, 0.0);
            }
        }
    }

    #[test]
    fn dirsa_scenario_indices_match_shock_order() {
        let set = DirsaScenarioSet::new(
            baseline_treasury(),
            vec![
                TreasuryRateShock::parallel("a", 10.0, &[120]),
                TreasuryRateShock::parallel("b", 20.0, &[120]),
                TreasuryRateShock::parallel("c", 30.0, &[120]),
            ],
            1,
        );
        let scenarios = set.generate();
        assert_eq!(scenarios[0].scenario_index, 0);
        assert_eq!(scenarios[1].scenario_index, 1);
        assert_eq!(scenarios[2].scenario_index, 2);
    }

    #[test]
    fn shocks_serialize_round_trip_through_json() {
        let shock = TreasuryRateShock::parallel("plus 100", 100.0, &[3, 12, 60, 120]);
        let json = serde_json::to_string(&shock).unwrap();
        let decoded: TreasuryRateShock = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.label, shock.label);
        assert_eq!(decoded.shifts, shock.shifts);
    }

    /// CIR/GOES-like month where the instantaneous short rate (`risk_free_rate`)
    /// differs from the shortest finite-tenor yield (`yield_curve[0].1`).
    fn make_cir_month() -> GeneratedMonth {
        let mut m = make_month(baseline_treasury());
        // Shortest curve tenor (3m) is 3.57%; instantaneous short rate is 2.10%.
        m.risk_free_rate = 0.021;
        m
    }

    #[test]
    fn parallel_shock_preserves_short_rate_to_shortest_tenor_spread_on_cir_path() {
        let base = make_cir_month();
        let base_spread = base.yield_curve[0].1 - base.risk_free_rate;
        let mut shocked = base.clone();
        let shock = TreasuryRateShock::parallel("plus 100", 100.0, &[3, 12, 24, 60, 120, 360]);

        assert!((shock.short_rate_delta(&base.yield_curve) - 0.01).abs() < 1e-15);
        shock.apply_to_month(&mut shocked);

        assert!(
            ((shocked.risk_free_rate - base.risk_free_rate) - 0.01).abs() < 1e-15,
            "expected additive +100bp on short rate, got {}",
            shocked.risk_free_rate
        );
        let shocked_spread = shocked.yield_curve[0].1 - shocked.risk_free_rate;
        assert!(
            (shocked_spread - base_spread).abs() < 1e-15,
            "spread between shortest tenor and short rate must be preserved: {base_spread} vs {shocked_spread}"
        );
    }

    #[test]
    fn shortest_tenor_krd_shifts_short_rate_additively_on_cir_path() {
        let base = make_cir_month();
        let mut shocked = base.clone();
        let shock = TreasuryRateShock::key_rate("3m +25", 3, 25.0);

        assert!((shock.short_rate_delta(&base.yield_curve) - 0.0025).abs() < 1e-15);
        shock.apply_to_month(&mut shocked);

        assert!(
            ((shocked.risk_free_rate - base.risk_free_rate) - 0.0025).abs() < 1e-15,
            "3m KRD must shift short rate additively by +25bp, got {}",
            shocked.risk_free_rate
        );
        // Must NOT overwrite short rate with the 3m yield (0.0357 + 0.0025).
        assert!((shocked.risk_free_rate - 0.0382).abs() > 1e-3);
    }

    #[test]
    fn interior_krd_leaves_short_rate_bit_identical_on_cir_path() {
        let base = make_cir_month();
        let mut shocked = base.clone();
        let shock = TreasuryRateShock::key_rate("10y +25", 120, 25.0);

        assert_eq!(shock.short_rate_delta(&base.yield_curve), 0.0);
        shock.apply_to_month(&mut shocked);

        assert_eq!(
            shocked.risk_free_rate.to_bits(),
            base.risk_free_rate.to_bits(),
            "interior KRD must not touch risk_free_rate"
        );
    }

    #[test]
    fn noop_shock_leaves_cir_short_rate_bit_identical() {
        let base = make_cir_month();
        let mut shocked = base.clone();
        let shock = TreasuryRateShock::default();

        shock.apply_to_month(&mut shocked);

        assert_eq!(
            shocked.risk_free_rate.to_bits(),
            base.risk_free_rate.to_bits()
        );
        assert_eq!(shocked.yield_curve, base.yield_curve);
    }

    #[test]
    fn empty_curve_shock_leaves_short_rate_unchanged() {
        let mut month = make_cir_month();
        month.yield_curve.clear();
        let orig_short = month.risk_free_rate;
        let shock = TreasuryRateShock::parallel("plus 100", 100.0, &[3, 12, 60]);

        assert_eq!(shock.short_rate_delta(&month.yield_curve), 0.0);
        shock.apply_to_month(&mut month);

        assert_eq!(month.risk_free_rate.to_bits(), orig_short.to_bits());
    }

    fn make_rich_cir_scenario() -> GeneratedScenario {
        let base_curve = baseline_treasury();
        let months = (0..6)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.021 + 0.0005 * m as f64,
                credit_spread: 0.0125,
                yield_curve: base_curve
                    .iter()
                    .map(|&(t, r)| (t, r + 0.0002 * m as f64))
                    .collect(),
                equity_return: Some(0.006 - 0.001 * m as f64),
                asset_class_returns: Some(vec![
                    (AssetClass::Equity, 0.007),
                    (AssetClass::FixedIncome, 0.003),
                ]),
                factor_values: [0.01, 0.008, 0.003],
                derived: vec![(DerivedKey::EarnedRate, 0.042)],
            })
            .collect();
        GeneratedScenario {
            scenario_index: 7,
            months,
        }
    }

    fn assert_view_bit_identical_to_owned(view: ScenarioView<'_>, expected: &GeneratedScenario) {
        assert_eq!(view.scenario_index(), expected.scenario_index);
        assert_eq!(view.len(), expected.months.len());
        assert_eq!(view.is_empty(), expected.months.is_empty());

        for (vm, em) in view.months().zip(&expected.months) {
            assert_eq!(vm.month(), em.month);
            assert_eq!(vm.risk_free_rate().to_bits(), em.risk_free_rate.to_bits());
            assert_eq!(vm.credit_spread().to_bits(), em.credit_spread.to_bits());
            assert_eq!(vm.yield_curve_len(), em.yield_curve.len());
            let view_curve: Vec<(u32, f64)> = vm.yield_curve_iter().collect();
            assert_eq!(view_curve.len(), em.yield_curve.len());
            for (&(vt, vr), &(et, er)) in view_curve.iter().zip(&em.yield_curve) {
                assert_eq!(vt, et);
                assert_eq!(vr.to_bits(), er.to_bits(), "tenor {vt} bit mismatch");
            }
            assert_eq!(vm.yield_curve_vec(), view_curve);
            assert_eq!(vm.yield_curve_cow().as_ref(), view_curve.as_slice());
            assert_eq!(vm.equity_return(), em.equity_return);
            assert_eq!(vm.asset_class_returns(), em.asset_class_returns.as_deref());
            assert_eq!(vm.factor_values(), em.factor_values);
            assert_eq!(vm.derived(), em.derived.as_slice());
        }

        let materialized = view.to_owned_scenario();
        assert_eq!(materialized.scenario_index, expected.scenario_index);
        assert_eq!(materialized.months.len(), expected.months.len());
        for (mm, em) in materialized.months.iter().zip(&expected.months) {
            assert_eq!(mm.month, em.month);
            assert_eq!(mm.risk_free_rate.to_bits(), em.risk_free_rate.to_bits());
            assert_eq!(mm.yield_curve, em.yield_curve);
            assert_eq!(mm.credit_spread.to_bits(), em.credit_spread.to_bits());
            assert_eq!(mm.equity_return, em.equity_return);
            assert_eq!(mm.asset_class_returns, em.asset_class_returns);
            assert_eq!(mm.factor_values, em.factor_values);
            assert_eq!(mm.derived, em.derived);
        }
    }

    #[test]
    fn shocked_scenario_view_is_bit_identical_to_apply() {
        let base = make_rich_cir_scenario();
        let all_tenors = [3, 12, 24, 60, 120, 360];
        let shocks = [
            TreasuryRateShock::parallel("par +100", 100.0, &all_tenors),
            TreasuryRateShock::parallel("par -50", -50.0, &all_tenors),
            TreasuryRateShock::key_rate("3m +25", 3, 25.0),
            TreasuryRateShock::key_rate("10y -25", 120, -25.0),
            TreasuryRateShock::default(),
        ];

        for shock in &shocks {
            let mut expected = base.clone();
            shock.apply(std::slice::from_mut(&mut expected));

            let borrowed = ShockedScenario::new(&base, shock);
            assert_view_bit_identical_to_owned(borrowed.as_view(), &expected);

            let owned_shock = ShockedScenario::with_owned_shock(&base, shock.clone());
            assert_view_bit_identical_to_owned(owned_shock.as_view(), &expected);
        }
    }

    #[test]
    fn dirsa_views_are_bit_identical_to_generate() {
        let all_tenors = [3, 12, 24, 60, 120, 360];
        let set = DirsaScenarioSet::new(
            baseline_treasury(),
            vec![
                TreasuryRateShock::parallel("par +100", 100.0, &all_tenors),
                TreasuryRateShock::key_rate("10y +25", 120, 25.0),
                TreasuryRateShock::default(),
            ],
            12,
        );

        let generated = set.generate();
        let views = set.views();
        assert_eq!(views.len(), generated.len());
        assert!(!views.is_empty());

        for (view, expected) in views.iter().zip(&generated) {
            assert!(view.base_scenario().is_none());
            assert_view_bit_identical_to_owned(view, expected);
        }
    }

    #[test]
    fn month_view_yield_curve_cow_borrows_when_unshocked() {
        let base = make_rich_cir_scenario();
        let base_view = ScenarioView::from(&base);
        let m0 = base_view.first_month().unwrap();
        assert!(matches!(m0.yield_curve_cow(), Cow::Borrowed(_)));

        let set = DirsaScenarioSet::new(
            baseline_treasury(),
            vec![TreasuryRateShock::key_rate("10y +25", 120, 25.0)],
            3,
        );
        let views = set.views();
        let dm0 = views.get(0).unwrap().first_month().unwrap();
        assert!(matches!(dm0.yield_curve_cow(), Cow::Borrowed(_)));

        let shock = TreasuryRateShock::key_rate("10y +25", 120, 25.0);
        let shocked = ShockedScenario::new(&base, &shock);
        let sm0 = shocked.as_view().first_month().unwrap();
        assert!(matches!(sm0.yield_curve_cow(), Cow::Owned(_)));
    }

    #[test]
    fn month_view_interp_yield_at_matches_linear_and_flat_clamping() {
        let base = make_rich_cir_scenario();
        let shock = TreasuryRateShock::key_rate("60m +100", 60, 100.0);
        let shocked = ShockedScenario::new(&base, &shock);
        let m0 = shocked.as_view().first_month().unwrap();

        // Below shortest (3m) clamps flat to 3m rate (unshocked 0.0357).
        assert!((m0.interp_yield_at(1) - 0.0357).abs() < 1e-15);
        assert!((m0.interp_yield_at(3) - 0.0357).abs() < 1e-15);
        // Exact shocked 60m node: 0.03677 + 0.01 = 0.04677.
        assert!((m0.interp_yield_at(60) - 0.04677).abs() < 1e-15);
        // Midpoint between 24m (0.03475) and 60m (0.04677) at 42m.
        let expected_42 = 0.5 * (0.03475 + 0.04677);
        assert!((m0.interp_yield_at(42) - expected_42).abs() < 1e-15);
        // Above longest (360m) clamps flat to 360m rate (0.0475).
        assert!((m0.interp_yield_at(720) - 0.0475).abs() < 1e-15);

        // Empty curve returns 0.0.
        let empty = ScenarioView::ConstantCurve {
            scenario_index: 0,
            projection_months: 1,
            risk_free_rate: 0.0,
            yield_curve: &[],
        };
        assert_eq!(empty.first_month().unwrap().interp_yield_at(60), 0.0);
    }

    #[test]
    fn shocked_scenario_set_indexes_and_matches_owned_apply() {
        let base = make_rich_cir_scenario(); // scenario_index = 7
        let shocks = vec![
            TreasuryRateShock::parallel("par +50", 50.0, &[3, 12, 24, 60, 120, 360]),
            TreasuryRateShock::key_rate("10y -25", 120, -25.0),
        ];

        let set = ShockedScenarioSet::new(base.clone(), shocks.clone());
        assert_eq!(set.len(), 3);
        assert!(!set.is_empty());
        assert_eq!(set.baseline().scenario_index, 0);
        assert_eq!(set.shocks().len(), 2);

        let mut expected0 = base.clone();
        expected0.scenario_index = 0;
        assert_view_bit_identical_to_owned(set.get(0).unwrap(), &expected0);

        for (i, shock) in shocks.iter().enumerate() {
            let mut expected = base.clone();
            expected.scenario_index = (i + 1) as u32;
            shock.apply(std::slice::from_mut(&mut expected));
            assert_view_bit_identical_to_owned(set.get(i + 1).unwrap(), &expected);
        }
        assert!(set.get(3).is_none());
        assert_eq!(set.to_owned_scenarios().len(), 3);
    }

    #[test]
    fn view_types_implement_copy_send_sync() {
        fn assert_copy_send_sync<T: Copy + Send + Sync>() {}
        fn assert_send_sync<T: Send + Sync>() {}

        assert_copy_send_sync::<ScenarioView<'_>>();
        assert_copy_send_sync::<MonthView<'_>>();
        assert_send_sync::<ShockedScenario<'_>>();
        assert_send_sync::<ShockedScenarioSet>();
        assert_send_sync::<DirsaScenarioViews>();
    }
}
