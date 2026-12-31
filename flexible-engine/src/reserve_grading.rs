//! **reserve-horizon-grading PR-2** — the grade controller (pure math).
//!
//! Inner-loop stochastic reserves are reliable and worth their cost only over a
//! finite near-term horizon; far out, assumption/parameter error dominates and a
//! single best-estimate path is a thin thread through a wide cone of uncertainty
//! (spec `scope.md` §1–2). This module grades a reserve series from the full
//! **stochastic** reserve, computed explicitly for the first `M` periods, down to
//! a cheap **deterministic** spine in the tail.
//!
//! ## Three zones (projection time `t`, in months from the valuation date)
//!
//! ```text
//!  zone 1: Stochastic      zone 2: Graded            zone 3: Deterministic
//!  R = R_stoch             R = grade(R_det, loading) R = R_det
//!  0 .......... M          M ......... min(M+N, T)   ............... T
//! ```
//!
//! Zone 1 is the engine's existing stochastic reserve; zone 3 is the deterministic
//! spine (`R_det`) that runs the whole horizon and satisfies terminal convergence
//! by construction (`R_det(T) = V_T`). This controller owns **zone 2**: a *loading*
//! carried on the spine that interpolates between two anchors —
//!
//! - at the grade start `M`: the loading reproduces the last stochastic value
//!   exactly (**continuous handoff**); and
//! - at the grade end `min(M+N, T)`: the loading is **neutral** (additive `0` /
//!   multiplicative `1`), so the series is pure `R_det` thereafter and terminal
//!   convergence is inherited.
//!
//! The anchors `(R_stoch, R_det)` are captured **once**, at the last zone-1 firing,
//! and threaded to every zone-2 firing — so zone 2 never evaluates a stochastic
//! loop (the cost bound, spec NFR-2).
//!
//! ## Loading forms
//!
//! - [`LoadingForm::Additive`] (default, robust): `R = R_det + L`,
//!   `L = (1 - w) · (R_stoch@M − R_det@M)`, `L → 0`. No division — works for any
//!   base, including thin/negative deterministic reserves (e.g. deep
//!   out-of-the-money guarantees).
//! - [`LoadingForm::Multiplicative`] (opt-in): `R = R_det · k`,
//!   `k = 1 + (1 - w) · (R_stoch@M / R_det@M − 1)`, `k → 1`. Only sensible for a
//!   materially **positive** deterministic base; below `materiality_floor` it
//!   **falls back to additive** ([`AppliedForm::AdditiveFallback`]) so the OTM
//!   divide-by-zero degeneracy cannot occur.
//!
//! Everything here is pure scalar arithmetic — no engine types, no I/O, no RNG —
//! so it is bit-reproducible (spec NFR-4) and unit-testable in isolation. The
//! engine wiring (capturing anchors at `M`, choosing when to fire stochastic) is
//! PR-3.

use serde::{Deserialize, Serialize};

use actuarial_math::error::{ActuarialError, ActuarialResult};

/// Smallest deterministic base accepted for the multiplicative ratio, regardless
/// of a (possibly misconfigured) `materiality_floor`. Guarantees the ratio
/// `R_stoch@M / R_det@M` is always finite.
const MIN_MULTIPLICATIVE_BASE: f64 = 1e-9;

/// Which regime a firing date falls in along the grade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GradeZone {
    /// `t ≤ M` — full stochastic reserve (the engine's existing path).
    Stochastic,
    /// `M < t ≤ min(M+N, T)` — graded blend of the deterministic spine and a
    /// decaying loading.
    Graded,
    /// `t > min(M+N, T)` — pure deterministic reserve.
    Deterministic,
}

/// Loading form applied in the graded zone.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum LoadingForm {
    /// Carry the stochastic residual as an absolute amount decaying to zero.
    /// Robust for all bases (no division).
    Additive,
    /// Carry the stochastic loading as a ratio decaying to one. Requires a
    /// materially positive deterministic base; below `materiality_floor` it falls
    /// back to additive.
    Multiplicative {
        /// Minimum positive `R_det@M` for which the ratio form is used.
        materiality_floor: f64,
    },
}

/// Interpolation shape mapping grade position `frac ∈ [0,1]` to a decay weight
/// `w ∈ [0,1]` (`w = 0` reproduces the explicit loading; `w = 1` is neutral).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GradeShape {
    /// `w = frac`. The v1 default; the only shape currently implemented.
    Linear,
}

impl GradeShape {
    /// Decay weight `w ∈ [0,1]` for a grade position `frac` (clamped to `[0,1]`).
    fn weight(self, frac: f64) -> f64 {
        let frac = frac.clamp(0.0, 1.0);
        match self {
            GradeShape::Linear => frac,
        }
    }
}

/// The form actually applied at a graded firing (records any fallback, spec
/// NFR-3 auditability).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AppliedForm {
    /// Additive loading `L`: `reserve = R_det + L`.
    Additive {
        /// The applied loading amount.
        loading: f64,
    },
    /// Multiplicative factor `k`: `reserve = R_det · k`.
    Multiplicative {
        /// The applied factor.
        factor: f64,
    },
    /// Multiplicative was requested but the deterministic base was below the
    /// materiality floor; additive loading `L` was applied instead.
    AdditiveFallback {
        /// The applied loading amount.
        loading: f64,
    },
}

/// The stochastic/deterministic reserve pair captured at the last zone-1 firing
/// (`t = M`). Threaded to every zone-2 firing so zone 2 needs no stochastic loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradeAnchors {
    /// Stochastic reserve at `M`.
    pub r_stoch_at_m: f64,
    /// Deterministic reserve at `M`.
    pub r_det_at_m: f64,
}

/// A resolved reserve for one firing in the graded/deterministic region.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedReserve {
    /// The zone this firing fell in.
    pub zone: GradeZone,
    /// The reserve value the basis exposes downstream.
    pub reported: f64,
    /// The form applied — `Some` only in the graded zone.
    pub applied: Option<AppliedForm>,
}

/// Horizon configuration for one basis's grade (all periods in **months**).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradeConfig {
    /// Zone-1 length `M`: full stochastic for `t ≤ M`.
    pub m_months: u32,
    /// Grade length `N`: zone 2 spans `M < t ≤ min(M+N, T)`.
    pub n_months: u32,
    /// Contract terminal `T` (last in-force month). Caps the grade end.
    pub terminal_months: u32,
    /// Loading form.
    pub form: LoadingForm,
    /// Interpolation shape.
    pub shape: GradeShape,
}

impl GradeConfig {
    /// Validate the configuration.
    ///
    /// `M` must not exceed `T` (zone 1 cannot run past contract end), and a
    /// multiplicative `materiality_floor` must be strictly positive.
    pub fn validate(&self) -> ActuarialResult<()> {
        if self.m_months > self.terminal_months {
            return Err(ActuarialError::Validation(format!(
                "grade M ({}) exceeds terminal T ({})",
                self.m_months, self.terminal_months
            )));
        }
        if let LoadingForm::Multiplicative { materiality_floor } = self.form
            && (materiality_floor <= 0.0 || materiality_floor.is_nan())
        {
            return Err(ActuarialError::Validation(format!(
                "multiplicative materiality_floor must be > 0, got {materiality_floor}"
            )));
        }
        Ok(())
    }

    /// The grade end, `min(M + N, T)`. Equal to `M` when the grade window is
    /// degenerate (`N = 0` or already at/over terminal) — i.e. no graded zone.
    pub fn grade_end(&self) -> u32 {
        self.m_months
            .saturating_add(self.n_months)
            .min(self.terminal_months)
    }

    /// Classify a firing month into its zone.
    pub fn zone(&self, t_months: u32) -> GradeZone {
        classify(self.m_months, self.n_months, self.terminal_months, t_months)
    }

    /// Resolve the reported reserve for a firing **after** zone 1 (`t > M`),
    /// given the deterministic spine at this firing and the anchors captured at
    /// `M`. The stochastic (zone-1) region is the engine's own path and is not
    /// handled here.
    ///
    /// In the graded zone the loading is applied; in the deterministic zone the
    /// spine passes through unchanged (so `reported = R_det(T) = V_T` at
    /// terminal, the mechanism behind the FR-5 invariant).
    pub fn resolve(&self, t_months: u32, r_det_t: f64, anchors: GradeAnchors) -> ResolvedReserve {
        debug_assert!(
            t_months > self.m_months,
            "resolve() is for firings after zone 1 (t > M); zone 1 uses the engine's R_stoch"
        );
        match self.zone(t_months) {
            GradeZone::Graded => {
                let frac =
                    grade_fraction(self.m_months, self.n_months, self.terminal_months, t_months);
                let (reported, applied) = graded_reserve(
                    self.form,
                    self.shape,
                    r_det_t,
                    anchors.r_stoch_at_m,
                    anchors.r_det_at_m,
                    frac,
                );
                ResolvedReserve {
                    zone: GradeZone::Graded,
                    reported,
                    applied: Some(applied),
                }
            }
            zone => ResolvedReserve {
                // Deterministic (or, defensively, Stochastic): spine pass-through.
                zone,
                reported: r_det_t,
                applied: None,
            },
        }
    }
}

/// Per-basis grade settings carried in run configuration.
///
/// Identical to [`GradeConfig`] except the contract terminal `T` is **not**
/// stored — it is a per-policy quantity supplied at use time via [`to_config`]
/// (`Self::to_config`), since one config applies to a whole block of policies
/// with differing maturities.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GradeBasisConfig {
    /// Zone-1 length `M` (months).
    pub m_months: u32,
    /// Grade length `N` (months).
    pub n_months: u32,
    /// Loading form.
    pub form: LoadingForm,
    /// Interpolation shape.
    pub shape: GradeShape,
}

impl GradeBasisConfig {
    /// Build a full [`GradeConfig`] by supplying the per-policy terminal `T`.
    pub fn to_config(self, terminal_months: u32) -> GradeConfig {
        GradeConfig {
            m_months: self.m_months,
            n_months: self.n_months,
            terminal_months,
            form: self.form,
            shape: self.shape,
        }
    }
}

/// Margin (months) added beyond a measure's consumed window before the
/// stochastic→deterministic handoff, so the grade seam falls **outside** the
/// reported window (a blip there never reaches the consumer — spec §4).
const DEFAULT_MARGIN_MONTHS: u32 = 12;
/// Grade length `N` (months) over which the stochastic loading decays to neutral.
const DEFAULT_GRADE_MONTHS: u32 = 24;

/// A reserve-projection **measure** — the use-case that drives the detailed
/// (full-stochastic) horizon. This is the single source of truth for grading on
/// a run, so raw `M`/`N` knobs are never the user-facing surface (spec FR-6):
/// the user picks *what they're computing*, and the horizon is derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReserveMeasure {
    /// Best-estimate cash-flow / liquidity planning over a finite window.
    /// Full stochastic to `years + margin`, graded thereafter.
    LiquidityPlan {
        /// Consumed planning window, in years.
        years: u32,
    },
    /// Distributable earnings / embedded value: forecast near, adequacy far.
    /// Full stochastic to `detail_years + margin`, graded thereafter.
    EmbeddedValue {
        /// Near-term detailed window, in years.
        detail_years: u32,
    },
    /// t=0 balance-sheet sensitivity (rate shock). Grading does not apply — the
    /// measure is a single valuation date — so no horizon/grade is produced.
    RateShockSensitivity,
}

impl<'de> Deserialize<'de> for ReserveMeasure {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Raw {
            LiquidityPlan { years: u32 },
            EmbeddedValue { detail_years: u32 },
            RateShockSensitivity,
        }

        let raw: Raw = actuarial_math::common::deserialize_strict_tagged(
            deserializer,
            "kind",
            &["liquidity_plan", "embedded_value", "rate_shock_sensitivity"],
            |v| match v {
                "liquidity_plan" => Some(&["years"]),
                "embedded_value" => Some(&["detail_years"]),
                "rate_shock_sensitivity" => Some(&[]),
                _ => None,
            },
        )?;
        Ok(match raw {
            Raw::LiquidityPlan { years } => Self::LiquidityPlan { years },
            Raw::EmbeddedValue { detail_years } => Self::EmbeddedValue { detail_years },
            Raw::RateShockSensitivity => Self::RateShockSensitivity,
        })
    }
}

impl ReserveMeasure {
    /// The per-basis grade settings this measure implies, or `None` when grading
    /// does not apply. The contract terminal `T` is supplied per-policy later via
    /// [`GradeBasisConfig::to_config`]; here the measure fixes only the horizon
    /// `M = consumed_window + margin`, the grade length `N`, and the form.
    pub fn grade_profile(&self) -> Option<GradeBasisConfig> {
        let window_years = match self {
            ReserveMeasure::LiquidityPlan { years } => *years,
            ReserveMeasure::EmbeddedValue { detail_years } => *detail_years,
            ReserveMeasure::RateShockSensitivity => return None,
        };
        Some(GradeBasisConfig {
            m_months: window_years * 12 + DEFAULT_MARGIN_MONTHS,
            n_months: DEFAULT_GRADE_MONTHS,
            form: LoadingForm::Additive,
            shape: GradeShape::Linear,
        })
    }
}

/// Classify a firing month into its [`GradeZone`].
pub fn classify(m_months: u32, n_months: u32, terminal_months: u32, t_months: u32) -> GradeZone {
    if t_months <= m_months {
        return GradeZone::Stochastic;
    }
    let grade_end = m_months.saturating_add(n_months).min(terminal_months);
    if grade_end > m_months && t_months <= grade_end {
        GradeZone::Graded
    } else {
        GradeZone::Deterministic
    }
}

/// Position within the grade window, in `[0,1]`: `0` at the grade start `M`, `1`
/// at the grade end `min(M+N, T)`. Returns `1.0` (neutral) for a degenerate
/// window (`N = 0` or already at terminal).
pub fn grade_fraction(m_months: u32, n_months: u32, terminal_months: u32, t_months: u32) -> f64 {
    let grade_end = m_months.saturating_add(n_months).min(terminal_months);
    if grade_end <= m_months {
        return 1.0;
    }
    let num = t_months.saturating_sub(m_months) as f64;
    let den = (grade_end - m_months) as f64;
    (num / den).clamp(0.0, 1.0)
}

/// Apply the graded loading to the deterministic spine at one firing.
///
/// `frac` is the position within the grade window (`0` at `M`, `1` at the grade
/// end). The loading decays from its explicit value at `M` (continuous handoff)
/// to neutral at the grade end.
///
/// Returns the graded reserve and the [`AppliedForm`] actually used (which
/// records an additive fallback when a multiplicative form meets a sub-floor
/// deterministic base).
pub fn graded_reserve(
    form: LoadingForm,
    shape: GradeShape,
    r_det_t: f64,
    r_stoch_at_m: f64,
    r_det_at_m: f64,
    frac: f64,
) -> (f64, AppliedForm) {
    let decay = 1.0 - shape.weight(frac); // 1 at start → 0 at grade end
    let residual = r_stoch_at_m - r_det_at_m;
    let additive = || {
        let loading = decay * residual;
        (r_det_t + loading, loading)
    };

    match form {
        LoadingForm::Multiplicative { materiality_floor }
            if r_det_at_m >= materiality_floor.max(MIN_MULTIPLICATIVE_BASE) =>
        {
            let ratio = r_stoch_at_m / r_det_at_m;
            let k = 1.0 + decay * (ratio - 1.0);
            (r_det_t * k, AppliedForm::Multiplicative { factor: k })
        }
        LoadingForm::Multiplicative { .. } => {
            // Deterministic base too thin (or non-positive) for a ratio.
            let (reserve, loading) = additive();
            (reserve, AppliedForm::AdditiveFallback { loading })
        }
        LoadingForm::Additive => {
            let (reserve, loading) = additive();
            (reserve, AppliedForm::Additive { loading })
        }
    }
}

/// **PR-1 / FR-5** — the contractually-fixed, basis-independent terminal
/// value `V_T` every reserve series must reach at contract end. The single
/// source of truth the terminal-convergence invariant asserts against.
///
/// A flexible-premium contract terminates at `maturity_age`, where it endows
/// for its account value — so the reserve held immediately before payout *is*
/// the account value. The three shapes the spec names collapse to this one
/// formula: an endowment is a UL whose AV has been funded to the specified
/// amount, a term-like UL (nothing accumulated) endows for `0`.
///
/// The value is **gross of policy loans**: statutory reserving carries the
/// loan as a separately admitted asset, so the reserve liability is held gross
/// (the same convention as [`crate::floors::csv_floor`], which is the floor
/// that delivers convergence in the dispatcher). The *benefit paid* at maturity
/// nets the loan (`(AV − loan).max(0)` in the projection loops); that is a cash
/// flow, not the reserve, and is deliberately not this function.
///
/// Per policy in force (the inner-loop convention, `inforce = 1.0`); callers
/// that want a block figure scale by inforce themselves, as they do for every
/// other reserve.
pub fn terminal_value(state: &crate::state::PolicyState) -> f64 {
    state.account_value.max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::FlexibleProductEngine;
    use crate::engine_assumptions::FlexibleAssumptions;
    use crate::inner_loop::InnerLoopValuation;
    use crate::product::UniversalLifeProduct;
    use crate::reserve_recipe::{
        AggregationSpec, FloorKind, FloorsSpec, ProjectionAnchor, ProjectionPathSpec,
        ProjectionsSpec, ReportedReserveRule, ReserveComponent, ReserveRecipe,
        ValuationPremiumSpec,
    };
    use crate::state::PolicyState;
    use crate::types::DeathBenefitOption;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use std::sync::Arc;

    const TOL: f64 = 1e-9;

    fn mult(floor: f64) -> LoadingForm {
        LoadingForm::Multiplicative {
            materiality_floor: floor,
        }
    }

    // ---- classify -------------------------------------------------------

    #[test]
    fn classify_zones() {
        // M=60, N=24, T=360. Grade end = 84.
        assert_eq!(classify(60, 24, 360, 0), GradeZone::Stochastic);
        assert_eq!(classify(60, 24, 360, 60), GradeZone::Stochastic); // inclusive at M
        assert_eq!(classify(60, 24, 360, 61), GradeZone::Graded);
        assert_eq!(classify(60, 24, 360, 84), GradeZone::Graded); // inclusive at grade end
        assert_eq!(classify(60, 24, 360, 85), GradeZone::Deterministic);
        assert_eq!(classify(60, 24, 360, 360), GradeZone::Deterministic);
    }

    #[test]
    fn classify_degenerate_no_grade_window() {
        // N=0 → no graded zone; everything past M is deterministic.
        assert_eq!(classify(60, 0, 360, 60), GradeZone::Stochastic);
        assert_eq!(classify(60, 0, 360, 61), GradeZone::Deterministic);
    }

    #[test]
    fn classify_grade_end_clamped_to_terminal() {
        // M=350, N=24, T=360 → grade end clamps to 360, not 374.
        assert_eq!(classify(350, 24, 360, 355), GradeZone::Graded);
        assert_eq!(classify(350, 24, 360, 360), GradeZone::Graded);
    }

    // ---- grade_fraction -------------------------------------------------

    #[test]
    fn grade_fraction_endpoints_and_midpoint() {
        // M=60, grade end 84, span 24.
        assert!((grade_fraction(60, 24, 360, 60) - 0.0).abs() < TOL);
        assert!((grade_fraction(60, 24, 360, 72) - 0.5).abs() < TOL);
        assert!((grade_fraction(60, 24, 360, 84) - 1.0).abs() < TOL);
        // beyond the window clamps to 1.0
        assert!((grade_fraction(60, 24, 360, 200) - 1.0).abs() < TOL);
    }

    #[test]
    fn grade_fraction_degenerate_is_neutral() {
        assert!((grade_fraction(60, 0, 360, 61) - 1.0).abs() < TOL);
    }

    // ---- continuity (FR-7): frac=0 reproduces R_stoch@M -----------------

    #[test]
    fn continuity_additive() {
        // At the handoff r_det_t == r_det_at_m.
        let (r, applied) = graded_reserve(
            LoadingForm::Additive,
            GradeShape::Linear,
            100.0,
            130.0,
            100.0,
            0.0,
        );
        assert!(
            (r - 130.0).abs() < TOL,
            "additive should reproduce R_stoch@M"
        );
        assert_eq!(applied, AppliedForm::Additive { loading: 30.0 });
    }

    #[test]
    fn continuity_multiplicative() {
        let (r, applied) = graded_reserve(mult(1.0), GradeShape::Linear, 100.0, 130.0, 100.0, 0.0);
        assert!(
            (r - 130.0).abs() < TOL,
            "multiplicative should reproduce R_stoch@M"
        );
        match applied {
            AppliedForm::Multiplicative { factor } => assert!((factor - 1.3).abs() < TOL),
            other => panic!("expected multiplicative, got {other:?}"),
        }
    }

    // ---- neutrality at grade end: frac=1 → R_det ------------------------

    #[test]
    fn neutral_at_grade_end_both_forms() {
        let r_det_t = 88.0;
        let (ra, aa) = graded_reserve(
            LoadingForm::Additive,
            GradeShape::Linear,
            r_det_t,
            130.0,
            100.0,
            1.0,
        );
        assert!((ra - r_det_t).abs() < TOL);
        assert_eq!(aa, AppliedForm::Additive { loading: 0.0 });

        let (rm, am) = graded_reserve(mult(1.0), GradeShape::Linear, r_det_t, 130.0, 100.0, 1.0);
        assert!((rm - r_det_t).abs() < TOL);
        assert_eq!(am, AppliedForm::Multiplicative { factor: 1.0 });
    }

    // ---- loading decays monotonically ----------------------------------

    #[test]
    fn additive_loading_decays_monotonically() {
        let mut prev = f64::INFINITY;
        for i in 0..=10 {
            let frac = i as f64 / 10.0;
            let (_, applied) = graded_reserve(
                LoadingForm::Additive,
                GradeShape::Linear,
                90.0,
                130.0,
                100.0,
                frac,
            );
            let AppliedForm::Additive { loading } = applied else {
                panic!()
            };
            assert!(
                loading <= prev + TOL,
                "loading must not increase: {loading} > {prev}"
            );
            assert!(loading >= -TOL, "positive residual ⇒ non-negative loading");
            prev = loading;
        }
        assert!((prev).abs() < TOL, "loading reaches 0 at grade end");
    }

    // ---- additive fallback (FR-4): OTM thin base ------------------------

    #[test]
    fn multiplicative_falls_back_when_base_below_floor() {
        // Deep OTM: R_det@M ≈ 0 but R_stoch@M positive.
        // At the handoff r_det_t == r_det_at_m == 0.5, so additive reproduces R_stoch@M = 40.
        let (r, applied) = graded_reserve(mult(10.0), GradeShape::Linear, 0.5, 40.0, 0.5, 0.0);
        match applied {
            AppliedForm::AdditiveFallback { loading } => assert!((loading - 39.5).abs() < TOL),
            other => panic!("expected additive fallback, got {other:?}"),
        }
        assert!((r - 40.0).abs() < TOL);
    }

    #[test]
    fn multiplicative_zero_base_no_nan_or_inf() {
        let (r, applied) = graded_reserve(mult(1.0), GradeShape::Linear, 12.0, 30.0, 0.0, 0.3);
        assert!(r.is_finite(), "must not divide by zero base");
        assert_matches!(applied, AppliedForm::AdditiveFallback { .. });
    }

    #[test]
    fn multiplicative_negative_base_falls_back() {
        // Negative deterministic base is not a sensible ratio denominator.
        let (r, applied) = graded_reserve(mult(1.0), GradeShape::Linear, -5.0, 20.0, -10.0, 0.4);
        assert!(r.is_finite());
        assert_matches!(applied, AppliedForm::AdditiveFallback { .. });
    }

    #[test]
    fn multiplicative_misconfigured_zero_floor_still_safe() {
        // Even if a floor of 0 sneaks past validation, MIN_MULTIPLICATIVE_BASE guards.
        let (r, applied) = graded_reserve(mult(0.0), GradeShape::Linear, 7.0, 25.0, 0.0, 0.2);
        assert!(r.is_finite());
        assert_matches!(applied, AppliedForm::AdditiveFallback { .. });
    }

    // ---- GradeConfig::resolve ------------------------------------------

    fn cfg(form: LoadingForm) -> GradeConfig {
        GradeConfig {
            m_months: 60,
            n_months: 24,
            terminal_months: 360,
            form,
            shape: GradeShape::Linear,
        }
    }

    #[test]
    fn resolve_graded_zone() {
        let c = cfg(LoadingForm::Additive);
        let anchors = GradeAnchors {
            r_stoch_at_m: 130.0,
            r_det_at_m: 100.0,
        };
        // t=72 → frac 0.5 → loading 0.5*30 = 15 on the spine.
        let out = c.resolve(72, 90.0, anchors);
        assert_eq!(out.zone, GradeZone::Graded);
        assert!((out.reported - 105.0).abs() < TOL);
        assert_eq!(out.applied, Some(AppliedForm::Additive { loading: 15.0 }));
    }

    #[test]
    fn resolve_deterministic_zone_passes_spine_through() {
        let c = cfg(LoadingForm::Additive);
        let anchors = GradeAnchors {
            r_stoch_at_m: 130.0,
            r_det_at_m: 100.0,
        };
        let out = c.resolve(200, 70.0, anchors);
        assert_eq!(out.zone, GradeZone::Deterministic);
        assert!((out.reported - 70.0).abs() < TOL);
        assert_eq!(out.applied, None);
    }

    #[test]
    fn resolve_terminal_returns_spine_for_invariant() {
        // The FR-5 mechanism: at terminal the spine R_det(T)=V_T passes through.
        let c = cfg(LoadingForm::Additive);
        let anchors = GradeAnchors {
            r_stoch_at_m: 130.0,
            r_det_at_m: 100.0,
        };
        let v_t = 0.0; // term policy
        let out = c.resolve(c.terminal_months, v_t, anchors);
        assert_eq!(out.zone, GradeZone::Deterministic);
        assert!((out.reported - v_t).abs() < TOL);
    }

    // ---- FR-5 terminal-convergence invariant (acceptance test 2) ---------

    #[test]
    fn grading_is_terminal_transparent_across_v_t_and_forms() {
        // FR-5: once the loading has decayed (at the grade end and everywhere
        // past it, through the terminal), the graded reserve equals the
        // deterministic spine *exactly* — for every basis terminal value `V_T`
        // (term ⇒ 0, endowment, UL account value) and BOTH loading forms. So if
        // the spine satisfies `R_det(T) = V_T`, the graded series does too.
        let grade_end = cfg(LoadingForm::Additive).grade_end(); // 84
        let anchors = GradeAnchors {
            r_stoch_at_m: 130.0, // SR != DR ⇒ a live loading that must fully decay
            r_det_at_m: 100.0,
        };
        for form in [LoadingForm::Additive, mult(1.0)] {
            let c = cfg(form);
            for &v_t in &[0.0_f64, 250_000.0, 12_345.67] {
                // At the grade end (still the Graded zone, frac = 1 ⇒ neutral),
                // one month past it, deep in the tail, and at the terminal.
                for &t in &[grade_end, grade_end + 1, 200, c.terminal_months] {
                    let out = c.resolve(t, v_t, anchors);
                    assert!(
                        (out.reported - v_t).abs() < TOL,
                        "form {form:?}, V_T {v_t}, t {t}: graded {} != spine V_T",
                        out.reported
                    );
                }
            }
        }
    }

    #[test]
    fn multiplicative_factor_decays_to_unity() {
        // Mirror of `additive_loading_decays_monotonically`: the factor falls
        // monotonically to exactly 1.0 (neutral) by the grade end.
        let mut prev = f64::INFINITY;
        for i in 0..=10 {
            let frac = i as f64 / 10.0;
            let (_, applied) =
                graded_reserve(mult(1.0), GradeShape::Linear, 90.0, 130.0, 100.0, frac);
            let AppliedForm::Multiplicative { factor } = applied else {
                panic!("expected multiplicative form")
            };
            assert!(
                factor <= prev + TOL,
                "factor must not increase: {factor} > {prev}"
            );
            assert!(factor >= 1.0 - TOL, "factor stays >= 1 for SR > DR");
            prev = factor;
        }
        assert!(
            (prev - 1.0).abs() < TOL,
            "factor reaches exactly 1.0 at grade end"
        );
    }

    // ---- validate -------------------------------------------------------

    #[test]
    fn validate_accepts_good_config() {
        assert!(cfg(LoadingForm::Additive).validate().is_ok());
        assert!(cfg(mult(1000.0)).validate().is_ok());
    }

    #[test]
    fn validate_rejects_m_past_terminal() {
        let c = GradeConfig {
            m_months: 400,
            n_months: 24,
            terminal_months: 360,
            form: LoadingForm::Additive,
            shape: GradeShape::Linear,
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_rejects_nonpositive_floor() {
        assert!(cfg(mult(0.0)).validate().is_err());
        assert!(cfg(mult(-1.0)).validate().is_err());
    }

    #[test]
    fn grade_end_clamps() {
        let c = GradeConfig {
            m_months: 350,
            n_months: 50,
            terminal_months: 360,
            form: LoadingForm::Additive,
            shape: GradeShape::Linear,
        };
        assert_eq!(c.grade_end(), 360);
    }

    // ---- ReserveMeasure -> grade profile --------------------------------

    #[test]
    fn liquidity_plan_horizon_is_window_plus_margin() {
        let p = ReserveMeasure::LiquidityPlan { years: 5 }
            .grade_profile()
            .expect("liquidity plan grades");
        assert_eq!(p.m_months, 5 * 12 + DEFAULT_MARGIN_MONTHS); // 72
        assert_eq!(p.n_months, DEFAULT_GRADE_MONTHS);
        assert_eq!(p.form, LoadingForm::Additive);
    }

    #[test]
    fn embedded_value_uses_detail_window() {
        let p = ReserveMeasure::EmbeddedValue { detail_years: 3 }
            .grade_profile()
            .expect("EV grades");
        assert_eq!(p.m_months, 3 * 12 + DEFAULT_MARGIN_MONTHS); // 48
    }

    #[test]
    fn rate_shock_does_not_grade() {
        assert!(
            ReserveMeasure::RateShockSensitivity
                .grade_profile()
                .is_none()
        );
    }

    #[test]
    fn measure_round_trips_through_serde() {
        let m = ReserveMeasure::LiquidityPlan { years: 5 };
        let json = serde_json::to_string(&m).unwrap();
        let back: ReserveMeasure = serde_json::from_str(&json).unwrap();
        assert_eq!(m, back);
    }

    // ---- FR-5: terminal value + the spine's terminal convergence (PR-1) ----

    #[test]
    fn terminal_value_is_account_value_gross_of_loan() {
        use crate::loans::LoanState;
        let product = UniversalLifeProduct::new("TV", 35, 100_000.0, 1200.0);
        let mut s = PolicyState::from_ul_product(&product, 0.0);

        s.account_value = 0.0; // term-like: nothing accumulated
        assert_eq!(terminal_value(&s), 0.0);

        s.account_value = 100_000.0; // endowment: funded to the specified amount
        assert_eq!(terminal_value(&s), 100_000.0);

        s.account_value = 37_512.4; // UL: whatever the fund holds
        assert_eq!(terminal_value(&s), 37_512.4);

        // A loan does not reduce the reserve terminal (held gross of the loan).
        s.loan_state = Some(LoanState {
            loan_balance: 10_000.0,
            ..Default::default()
        });
        assert_eq!(terminal_value(&s), 37_512.4);

        // A reserve is nonnegative; a negative AV (a lapsing state) terminates at 0.
        s.account_value = -5.0;
        assert_eq!(terminal_value(&s), 0.0);
    }

    // The deterministic spine, evaluated through the real dispatcher: a
    // gradeable recipe's `deterministic_tail_variant()` (what zones 2–3 run)
    // fired at the contract terminal must report exactly `V_T`. PR-5 proved the
    // grade never corrupts the spine; this is the other half of FR-5.

    fn flat_mortality(q_annual: f64) -> MortalityAssumptionSet {
        let rates = vec![q_annual; (85 - 20 + 1) * 50];
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        let pre = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(pre)
    }

    /// A VM-20-shaped gradeable recipe (`MaxOf{Dr, Sr}`, CFM on an
    /// at-valuation path, `[Zero, CSV]` floors) — the production shape minus
    /// the NPR floor, which needs a prescribed basis and adds nothing here.
    fn gradeable_recipe() -> ReserveRecipe {
        ReserveRecipe {
            projections: ProjectionsSpec::Named {
                paths: vec![ProjectionPathSpec {
                    name: "scenario_path".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: Some("unused_set".into()),
                    funding: Default::default(),
                }],
            },
            valuation_premium: ValuationPremiumSpec::CashFlowMethod {
                discount_at_naer: false,
                naer_config: None,
            },
            floors: FloorsSpec {
                stack: vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
            },
            aggregation: AggregationSpec::Cte { level: 0.7 },
            reported_reserve_rule: ReportedReserveRule::MaxOf {
                components: vec![ReserveComponent::Dr, ReserveComponent::Sr],
            },
            ..Default::default()
        }
    }

    /// The spine reserve at `months_to_terminal` before maturity, with the
    /// account value pinned to `av` at the firing.
    fn spine_reserve(av: f64, months_to_terminal: u32) -> f64 {
        spine_reserve_with(gradeable_recipe(), av, months_to_terminal)
    }

    fn spine_reserve_with(recipe: ReserveRecipe, av: f64, months_to_terminal: u32) -> f64 {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
        // Matures at 65 so the whole life of the contract sits inside the
        // 50-policy-year table; the terminal is policy month 361.
        let product = UniversalLifeProduct::new("SPINE_T", 35, 100_000.0, 1200.0)
            .with_db_option(DeathBenefitOption::LevelA)
            .with_maturity_age(65);
        let terminal_policy_month = (65 - 35) * 12 + 1;
        let mut state = PolicyState::from_ul_product(&product, 1200.0);
        state.policy_month = terminal_policy_month - months_to_terminal;
        state.attained_age_months = 65 * 12 - months_to_terminal;
        state.account_value = av;
        state.surrender_value = av;

        assert!(recipe.is_gradeable());
        let tail = recipe
            .deterministic_tail_variant()
            .expect("gradeable recipe has a tail variant");
        // The tail binds the set's deterministic (first) scenario: one 4% scenario,
        // so the binding is the base assumptions' own rate.
        let mut registry = crate::scenario_registry::ScenarioRegistry::new();
        registry
            .register_generated_set(
                "unused_set",
                vec![actuarial_math::scenario::GeneratedScenario {
                    scenario_index: 0,
                    months: vec![actuarial_math::scenario::GeneratedMonth {
                        month: 0,
                        risk_free_rate: 0.04,
                        credit_spread: 0.01,
                        yield_curve: vec![(12, 0.04)],
                        equity_return: None,
                        asset_class_returns: None,
                        factor_values: [0.0; 3],
                        derived: Vec::new(),
                    }],
                }],
            )
            .unwrap();
        let valuation = InnerLoopValuation {
            basis_name: "vm20".to_string(),
            assumptions,
            reserve_fn: Arc::new(|_| 0.0),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: Some(tail),
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: Some(&registry),
        };
        let mode = product.premium_mode.max(1);
        FlexibleProductEngine::new()
            .project_inner_loop_with_face_amount_recipe_aware(
                &state,
                &product,
                &valuation,
                1200.0 / mode as f64,
                12 / mode,
                100_000.0,
                None,
            )
            .expect("spine (tail variant) computes on the deterministic scenario")
            .reserve
    }

    #[test]
    fn spine_at_terminal_equals_terminal_value() {
        // term-like (nothing accumulated), endowment (funded to face), UL.
        for av in [0.0, 100_000.0, 37_512.4] {
            let r = spine_reserve(av, 0);
            let product = UniversalLifeProduct::new("TV", 35, 100_000.0, 1200.0);
            let mut s = PolicyState::from_ul_product(&product, 0.0);
            s.account_value = av;
            assert!(
                (r - terminal_value(&s)).abs() < TOL,
                "AV {av}: R_det(T) = {r} != V_T = {}",
                terminal_value(&s)
            );
        }
    }

    #[test]
    fn spine_is_finite_and_converges_over_the_last_year() {
        // Over the final policy year the spine is finite everywhere and lands
        // exactly on V_T at the terminal.
        let av = 37_512.4;
        for k in [12u32, 6, 1, 0] {
            let r = spine_reserve(av, k);
            assert!(r.is_finite(), "T-{k}: spine must be finite, got {r}");
            assert!(
                r >= 0.0,
                "T-{k}: floored spine must be nonnegative, got {r}"
            );
        }
        assert!((spine_reserve(av, 0) - av).abs() < TOL);
    }

    #[test]
    fn spine_carries_the_endowment_before_the_terminal_and_floors_at_it() {
        // The cash-flow method values every dollar paid out, the maturity
        // endowment included: one month before maturity, with the CSV floor
        // stripped, the spine is (almost all) the endowment PV — before the
        // path booked maturity it was one month of death claims (≈ 0). At the
        // terminal firing itself the reprojected path is empty (nothing left to
        // project), so there the CashSurrenderValue floor delivers V_T — which
        // is why a gradeable basis must carry it.
        let mut no_floor = gradeable_recipe();
        no_floor.floors = FloorsSpec {
            stack: vec![FloorKind::Zero],
        };
        let av = 37_512.4;
        let r_before = spine_reserve_with(no_floor.clone(), av, 1);
        assert!(
            (r_before - av).abs() < 0.02 * av,
            "T-1 without the floor: spine {r_before} must be ≈ the endowment {av}, not ~0"
        );
        let r_at = spine_reserve_with(no_floor, av, 0);
        assert!(
            (r_at - av).abs() > 1.0,
            "at T the path is empty; without the CSV floor the spine ({r_at}) cannot reach V_T ({av})"
        );
    }

    /// The legacy PV-accumulating inner loop (identity recipe — the
    /// `best_estimate` path) values the maturity endowment too: one month
    /// before maturity its reserve is ≈ the discounted account value, not one
    /// month of death claims. (Pre-fix on the maturity golden: 2,775 vs a
    /// 21,621 payout due the next month.)
    #[test]
    fn legacy_inner_loop_values_the_endowment_before_maturity() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
        let product = UniversalLifeProduct::new("LEGACY_T", 35, 100_000.0, 1200.0)
            .with_db_option(DeathBenefitOption::LevelA)
            .with_maturity_age(65);
        let av = 37_512.4;
        let mut state = PolicyState::from_ul_product(&product, 1200.0);
        state.policy_month = (65 - 35) * 12; // one month short of maturity
        state.attained_age_months = 65 * 12 - 1;
        state.account_value = av;
        state.surrender_value = av;

        let valuation = InnerLoopValuation {
            basis_name: "best_estimate".to_string(),
            assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: Some(0.0), // paid-up: benefits only
            floor_at_zero: false,
            recipe: None, // identity ⇒ legacy `project_inner_loop` path
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let mode = product.premium_mode.max(1);
        let result = FlexibleProductEngine::new()
            .project_inner_loop_with_face_amount_recipe_aware(
                &state,
                &product,
                &valuation,
                1200.0 / mode as f64,
                12 / mode,
                100_000.0,
                None,
            )
            .expect("legacy inner loop computes");
        assert_eq!(result.accumulator.months_projected, 1);
        assert!(
            (result.reserve - av).abs() < 0.02 * av,
            "legacy reserve one month before maturity {} must be ≈ the endowment {av}",
            result.reserve
        );
    }
}
