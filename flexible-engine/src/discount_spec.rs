//! Discount specification for a valuation basis (spot-rate-discount feature).
//!
//! `DiscountSpec` is the `[discount]` section of an `AssumptionBundle` and the
//! discount field of a `BasisAssumptions`. It is resolved to a
//! [`actuarial_math::interest::DiscountSource`] for the cash-flow prospective reserve
//! path. All variants are active: `Flat` (scalar), `ConstantCurve` /
//! `ConstantCurveFile` (Mode 1), `CurvesPerStep` (Mode 2, per valuation month),
//! and `DeriveFromYield` (Mode 3, bootstrapped from the economic-scenario yield
//! curve + spread per valuation month). The commutation/formula-reserve path
//! remains scalar (reads `discount_rate()`).
//!
//! # Backward compatibility
//!
//! A bare `[discount]` table with only `rate = 0.045` (no `mode` key) — and the
//! legacy in-file form `discount_rate = 0.045` on a `BasisAssumptions` — both
//! deserialize to [`DiscountSpec::Flat`], identical to the pre-feature behavior.
//!
//! # Serde strategy
//!
//! Serde does not support `#[serde(untagged)]` on a single variant of an
//! internally-tagged enum, so this type round-trips through [`DiscountRaw`] via
//! `#[serde(try_from / into)]`. The `mode` key selects the variant; its absence
//! means `Flat`.

use serde::{Deserialize, Serialize};

use super::derived::{BlendMeasure, GoesBlend};
use actuarial_math::interest::{DiscountSource, SpotCurve};

/// Default coupons per year for the par-to-spot bootstrap (semiannual).
pub fn default_coupon_frequency() -> u32 {
    2
}

/// Default asset class for the Mode 3 per-tenor `CreditSpreadTable` lookup.
/// Matches the dominant asset class in the production spread CSVs; a bundle
/// may override it (e.g. `"MBS"`, `"Muni"`) in the `[discount]` section.
pub fn default_asset_class() -> String {
    "Corporate".to_string()
}

/// Discount specification for a valuation basis.
///
/// See the module docs for the TOML shapes. Resolved to a
/// [`actuarial_math::interest::DiscountSource`] per valuation step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "DiscountRaw", into = "DiscountRaw")]
pub enum DiscountSpec {
    /// Scalar annual rate (default; `mode` omitted in TOML). Bit-identical to
    /// the pre-feature discounting path.
    Flat { rate: f64 },
    /// Mode 1a: inline spot-rate nodes `[[tenor_months, spot_rate], …]`. Reused
    /// (re-anchored) at every valuation step.
    ConstantCurve { curve: Vec<[f64; 2]> },
    /// Mode 1b: spot-rate nodes from an external two-column CSV
    /// (`tenor_months,spot_rate`).
    ConstantCurveFile { curve_file: String },
    /// Mode 2: one spot curve per valuation-month offset, from a three-column
    /// CSV (`valuation_month,tenor_months,spot_rate`).
    CurvesPerStep { curves_file: String },
    /// Mode 3: derive spot rates from the economic scenario's par yield curve
    /// plus a rating spread, bootstrapped to spot at each valuation step.
    DeriveFromYield {
        /// NAIC rating string (e.g. "A", "AA", "BBB").
        rating: String,
        /// Asset class for the per-tenor `CreditSpreadTable` lookup (matched
        /// against the `Asset_Class` column of the spread CSV, e.g. "Corporate",
        /// "MBS", "Muni"). Defaults to "Corporate".
        asset_class: String,
        /// Uniform additive spread over the par curve, in basis points. Used as
        /// a fallback when the `CreditSpreadTable` has no per-tenor spread for
        /// the (rating, asset_class) pair, or when no table is configured.
        spread_bps: f64,
        /// Coupons per year for the par-to-spot bootstrap (default semiannual).
        coupon_frequency: u32,
    },
    /// Smith-Wilson UFR extrapolation (esg-curve-construction S1). Observed
    /// liquid `(tenor_months, spot_rate)` nodes are read from `curve_file` and
    /// extrapolated to the Ultimate Forward Rate past the LLP; resolved to a
    /// `SpotCurve` at load (mirroring `ConstantCurveFile`).
    SmithWilson {
        /// Two-column CSV (`tenor_months,spot_rate`) of observed liquid nodes.
        curve_file: String,
        /// Ultimate Forward Rate, annual effective (may be negative).
        ufr: f64,
        /// Last Liquid Point — longest tenor with reliable market data.
        last_liquid_point_months: u32,
        /// Months from the LLP over which the forward grades to the UFR.
        convergence_period_months: u32,
        /// Convergence-speed parameter; `None` ⇒ derived (EIOPA-style).
        alpha: Option<f64>,
    },
    /// Nelson-Siegel parametric fit of observed `(tenor_months, spot_rate)`
    /// nodes read from `curve_file`; resolved to a `SpotCurve` at load.
    NelsonSiegel {
        /// Two-column CSV (`tenor_months,spot_rate`) of observed nodes to fit.
        curve_file: String,
    },
    /// Nelson-Siegel-Svensson parametric fit (second curvature) of observed
    /// nodes read from `curve_file`; resolved to a `SpotCurve` at load.
    NelsonSiegelSvensson {
        /// Two-column CSV (`tenor_months,spot_rate`) of observed nodes to fit.
        curve_file: String,
    },
    /// Scenario-derived spread (derived-assumptions): a [`GoesBlend`] over the
    /// procured GOES columns, resolved per `(scenario, month)` and read from the
    /// month's `derived` slot at consumption. Consistent with the scenario's own
    /// credit dynamics by construction. (Consumption wiring lands in PR-3b.)
    ScenarioBlend {
        /// The blend evaluated against each scenario month.
        blend: GoesBlend,
    },
    /// Scenario-consistent composite (derived-assumptions): an exact-tenor
    /// risk-free leg taken straight off the scenario yield curve at
    /// `curve_tenor_months`, plus a [`GoesBlend`] spread leg. (Consumption
    /// wiring lands in PR-3b.)
    ScenarioComposite {
        /// Tenor (months) of the risk-free leg, read off the scenario curve.
        curve_tenor_months: u32,
        /// The spread blend added to the risk-free leg.
        spread_leg: GoesBlend,
    },
    /// Modulated path (derived-assumptions Mode 2): a judgment graded spread
    /// (`current → ultimate` over `grading_months`) that *breathes* with a GOES
    /// `ExcessOverGovt` `signal` — additive `value(t) = path(t) + (signal(t) −
    /// signal(0))`. The company owns the level; GOES supplies the credit-cycle
    /// dynamics. Partially coupled by design (see design §4). (Consumption rides
    /// the per-step discount path.)
    ModulatedPath {
        /// Current (t=0) spread level, decimal (e.g. 0.0150 = 150 bps).
        current: f64,
        /// Ultimate (long-run) spread level the path grades toward, decimal.
        ultimate: f64,
        /// Months over which the path grades `current → ultimate` (linear).
        grading_months: u32,
        /// The `ExcessOverGovt` GOES blend supplying the per-month dynamics.
        signal: GoesBlend,
    },
    /// Named composite (derived-assumptions Mode 3): an exact-tenor risk-free leg
    /// plus a *named* rating spread (resolved from the run's `CreditSpreadTable`,
    /// `spread_bps` fallback) — a deliberately **decoupled** judgment construct
    /// (e.g. 10y UST + 10y AAA cost of capital). Carries no GOES blend, so it is
    /// structurally walled off from the scenario-derived surface (NFR-002); its
    /// use emits a decoupling warning at load.
    NamedComposite {
        /// Tenor (months) of the risk-free leg, read off the scenario curve.
        curve_tenor_months: u32,
        /// NAIC rating for the `CreditSpreadTable` lookup (e.g. "AAA").
        rating: String,
        /// Asset class for the spread lookup (defaults to "Corporate").
        asset_class: String,
        /// Flat additive spread (bps) fallback when the table has no entry.
        spread_bps: f64,
    },
}

/// Parameters extracted from [`DiscountSpec::DeriveFromYield`], carried on the
/// runtime assumptions so the ALM reserve loop can derive the spot curve from
/// the economic-scenario yield curve at each valuation month.
#[derive(Debug, Clone)]
pub struct DiscountDeriveParams {
    /// NAIC rating string, looked up per-tenor against the run's
    /// `CreditSpreadTable`; `spread_bps` is the flat fallback when the
    /// (rating, asset_class) pair is absent from the table.
    pub rating: String,
    /// Asset class for the per-tenor `CreditSpreadTable` lookup.
    pub asset_class: String,
    /// Uniform additive spread over the par yield curve, in basis points
    /// (fallback when no per-tenor spread is available).
    pub spread_bps: f64,
    /// Coupons per year for the par-to-spot bootstrap.
    pub coupon_frequency: u32,
}

impl DiscountSpec {
    /// Scalar discount rate proxy for the commutation/formula-reserve path
    /// (which is out of scope for curve discounting and reads a single rate).
    ///
    /// `Flat` returns its rate exactly. `ConstantCurve` returns the 10-year
    /// (120-month) node, or the first node if no 120-month node exists. The
    /// file-based and derived modes return `0.0`: they are resolved per
    /// valuation step in the cash-flow path and have no static scalar; the
    /// commutation path must not be used with them.
    pub fn scalar_rate(&self) -> f64 {
        match self {
            DiscountSpec::Flat { rate } => *rate,
            DiscountSpec::ConstantCurve { curve } => curve
                .iter()
                .find(|n| n[0] as u32 == 120)
                .map(|n| n[1])
                .or_else(|| curve.first().map(|n| n[1]))
                .unwrap_or(0.0),
            DiscountSpec::ConstantCurveFile { .. }
            | DiscountSpec::CurvesPerStep { .. }
            | DiscountSpec::DeriveFromYield { .. }
            | DiscountSpec::SmithWilson { .. }
            | DiscountSpec::NelsonSiegel { .. }
            | DiscountSpec::NelsonSiegelSvensson { .. }
            | DiscountSpec::ScenarioBlend { .. }
            | DiscountSpec::ScenarioComposite { .. }
            | DiscountSpec::ModulatedPath { .. }
            | DiscountSpec::NamedComposite { .. } => 0.0,
        }
    }

    /// Resolve to a [`DiscountSource`] for the modes that need no external IO
    /// or per-step context — i.e. the inline `ConstantCurve`. Returns `None` for
    /// `Flat` (callers fall back to flat at `discount_rate`) and for the
    /// file/per-step/derived modes, which are resolved where their inputs are
    /// available (engine binary loader / per valuation step).
    pub fn as_constant_discount_source(&self) -> Option<DiscountSource> {
        match self {
            DiscountSpec::ConstantCurve { curve } => {
                let nodes = curve.iter().map(|n| (n[0] as u32, n[1])).collect();
                Some(DiscountSource::Curve(SpotCurve::new(nodes)))
            }
            _ => None,
        }
    }

    /// Extract [`DiscountDeriveParams`] for `DeriveFromYield`; `None` otherwise.
    /// The ALM reserve loop uses these to bootstrap a spot curve from the
    /// economic-scenario yield curve at each valuation month (Mode 3).
    pub fn as_derive_params(&self) -> Option<DiscountDeriveParams> {
        match self {
            DiscountSpec::DeriveFromYield {
                rating,
                asset_class,
                spread_bps,
                coupon_frequency,
            } => Some(DiscountDeriveParams {
                rating: rating.clone(),
                asset_class: asset_class.clone(),
                spread_bps: *spread_bps,
                coupon_frequency: *coupon_frequency,
            }),
            _ => None,
        }
    }

    /// Human-readable label for the configured discount mode, for audit
    /// surfacing (`inspect` `BundleView`, `RunManifest`).
    pub fn mode_label(&self) -> String {
        match self {
            DiscountSpec::Flat { rate } => format!("flat({rate})"),
            DiscountSpec::ConstantCurve { .. } => "constant_curve".to_string(),
            DiscountSpec::ConstantCurveFile { curve_file } => {
                format!("constant_curve({curve_file})")
            }
            DiscountSpec::CurvesPerStep { curves_file } => {
                format!("curves_per_step({curves_file})")
            }
            DiscountSpec::DeriveFromYield {
                rating,
                asset_class,
                spread_bps,
                coupon_frequency,
            } => format!(
                "derive_from_yield({rating}/{asset_class}, {spread_bps}bps, f={coupon_frequency})"
            ),
            DiscountSpec::SmithWilson {
                ufr,
                last_liquid_point_months,
                ..
            } => format!("smith_wilson(ufr={ufr}, llp={last_liquid_point_months}mo)"),
            DiscountSpec::NelsonSiegel { curve_file } => format!("nelson_siegel({curve_file})"),
            DiscountSpec::NelsonSiegelSvensson { curve_file } => {
                format!("nelson_siegel_svensson({curve_file})")
            }
            DiscountSpec::ScenarioBlend { blend } => {
                format!(
                    "scenario_blend({:?}, {} terms)",
                    blend.measure,
                    blend.terms.len()
                )
            }
            DiscountSpec::ScenarioComposite {
                curve_tenor_months,
                spread_leg,
            } => format!(
                "scenario_composite(rate@{curve_tenor_months}mo + spread[{} terms])",
                spread_leg.terms.len()
            ),
            DiscountSpec::ModulatedPath {
                current,
                ultimate,
                grading_months,
                ..
            } => format!("modulated_path({current}→{ultimate} /{grading_months}mo + GOES signal)"),
            DiscountSpec::NamedComposite {
                curve_tenor_months,
                rating,
                ..
            } => format!("named_composite(rate@{curve_tenor_months}mo + {rating} spread)"),
        }
    }

    /// Validate the spec. Mirrors the legacy `discount_rate ∈ [0, 1]` bound for
    /// `Flat` and adds structural checks for the curve modes (REQ-018).
    pub fn validate(&self) -> Result<(), String> {
        match self {
            DiscountSpec::Flat { rate } => {
                if !rate.is_finite() || *rate < 0.0 || *rate > 1.0 {
                    return Err(format!("discount rate {rate} is outside [0.0, 1.0]"));
                }
            }
            DiscountSpec::ConstantCurve { curve } => {
                if curve.is_empty() {
                    return Err("constant_curve: curve must have at least one node".into());
                }
                for node in curve {
                    if node[0] <= 0.0 {
                        return Err(format!("constant_curve: tenor {} must be > 0", node[0]));
                    }
                    if !node[1].is_finite() {
                        return Err("constant_curve: spot rate must be finite".into());
                    }
                }
            }
            DiscountSpec::ConstantCurveFile { curve_file } => {
                if curve_file.trim().is_empty() {
                    return Err("constant_curve: curve_file path must not be empty".into());
                }
            }
            DiscountSpec::CurvesPerStep { curves_file } => {
                if curves_file.trim().is_empty() {
                    return Err("curves_per_step: curves_file path must not be empty".into());
                }
            }
            DiscountSpec::DeriveFromYield {
                rating,
                asset_class,
                spread_bps,
                coupon_frequency,
            } => {
                if rating.trim().is_empty() {
                    return Err("derive_from_yield: rating must not be empty".into());
                }
                if asset_class.trim().is_empty() {
                    return Err("derive_from_yield: asset_class must not be empty".into());
                }
                if !spread_bps.is_finite() {
                    return Err("derive_from_yield: spread_bps must be finite".into());
                }
                if *coupon_frequency == 0 || 12 % *coupon_frequency != 0 {
                    return Err(format!(
                        "derive_from_yield: coupon_frequency {coupon_frequency} must evenly divide 12"
                    ));
                }
            }
            DiscountSpec::SmithWilson {
                curve_file,
                ufr,
                last_liquid_point_months,
                convergence_period_months,
                alpha,
            } => {
                if curve_file.trim().is_empty() {
                    return Err("smith_wilson: curve_file path must not be empty".into());
                }
                if !ufr.is_finite() {
                    return Err("smith_wilson: ufr must be finite".into());
                }
                if *last_liquid_point_months == 0 {
                    return Err("smith_wilson: last_liquid_point_months must be > 0".into());
                }
                if *convergence_period_months == 0 {
                    return Err("smith_wilson: convergence_period_months must be > 0".into());
                }
                if let Some(a) = alpha
                    && (!a.is_finite() || *a <= 0.0)
                {
                    return Err("smith_wilson: alpha must be finite and > 0".into());
                }
            }
            DiscountSpec::NelsonSiegel { curve_file }
            | DiscountSpec::NelsonSiegelSvensson { curve_file } => {
                if curve_file.trim().is_empty() {
                    return Err("nelson_siegel: curve_file path must not be empty".into());
                }
            }
            // Structural blend validation only (weights, measure/govt consistency).
            // Column-existence + tenor-∈-33 checks are engine-side (they need the
            // GOES column catalog) and run when blends are collected (PR-3b).
            DiscountSpec::ScenarioBlend { blend } => {
                blend
                    .validate()
                    .map_err(|e| format!("scenario_blend: {e}"))?;
            }
            DiscountSpec::ScenarioComposite {
                curve_tenor_months,
                spread_leg,
            } => {
                if *curve_tenor_months == 0 {
                    return Err("scenario_composite: curve_tenor_months must be > 0".into());
                }
                spread_leg
                    .validate()
                    .map_err(|e| format!("scenario_composite: {e}"))?;
            }
            DiscountSpec::ModulatedPath {
                current,
                ultimate,
                grading_months,
                signal,
            } => {
                if !current.is_finite() || !ultimate.is_finite() {
                    return Err("modulated_path: current/ultimate must be finite".into());
                }
                if *grading_months == 0 {
                    return Err("modulated_path: grading_months must be > 0".into());
                }
                if signal.measure != BlendMeasure::ExcessOverGovt {
                    return Err("modulated_path: signal must be an `excess_over_govt` blend".into());
                }
                signal
                    .validate()
                    .map_err(|e| format!("modulated_path: {e}"))?;
            }
            DiscountSpec::NamedComposite {
                curve_tenor_months,
                rating,
                asset_class,
                spread_bps,
            } => {
                if *curve_tenor_months == 0 {
                    return Err("named_composite: curve_tenor_months must be > 0".into());
                }
                if rating.trim().is_empty() {
                    return Err("named_composite: rating must not be empty".into());
                }
                if asset_class.trim().is_empty() {
                    return Err("named_composite: asset_class must not be empty".into());
                }
                if !spread_bps.is_finite() {
                    return Err("named_composite: spread_bps must be finite".into());
                }
            }
        }
        Ok(())
    }
}

/// Flat-only deserializer for the legacy in-file `discount_rate = <f64>` form on
/// `BasisAssumptions`. Legacy bases cannot express curve modes (intentional);
/// curve discounting is configured in bundle `[discount]` sections.
pub fn flat_discount_from_f64<'de, D>(deserializer: D) -> Result<DiscountSpec, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let rate = f64::deserialize(deserializer)?;
    Ok(DiscountSpec::Flat { rate })
}

/// Serializer companion to [`flat_discount_from_f64`] — writes the scalar rate
/// back as a bare `discount_rate = <f64>` value.
pub fn flat_discount_to_f64<S>(spec: &DiscountSpec, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_f64(spec.scalar_rate())
}

// ---------------------------------------------------------------------------
// Raw representation for serde round-tripping of the `[discount]` table form.
// ---------------------------------------------------------------------------

/// Flat representation of every `[discount]` field; the `mode` key selects the
/// `DiscountSpec` variant on the way in, and is emitted (except for `Flat`) on
/// the way out.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscountRaw {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curve: Option<Vec<[f64; 2]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curve_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curves_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rating: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asset_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spread_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coupon_frequency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ufr: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_liquid_point_months: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    convergence_period_months: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alpha: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blend: Option<GoesBlend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curve_tenor_months: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spread_leg: Option<GoesBlend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ultimate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grading_months: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<GoesBlend>,
}

impl TryFrom<DiscountRaw> for DiscountSpec {
    type Error = String;

    fn try_from(raw: DiscountRaw) -> Result<Self, Self::Error> {
        let mode = raw.mode.as_deref();
        let spec = match mode {
            None | Some("flat") => DiscountSpec::Flat {
                rate: raw
                    .rate
                    .ok_or_else(|| "[discount]: flat mode requires `rate`".to_string())?,
            },
            Some("constant_curve") => match (raw.curve_file, raw.curve) {
                (Some(curve_file), _) => DiscountSpec::ConstantCurveFile { curve_file },
                (None, Some(curve)) => DiscountSpec::ConstantCurve { curve },
                (None, None) => {
                    return Err(
                        "[discount]: constant_curve requires `curve` or `curve_file`".into(),
                    );
                }
            },
            Some("curves_per_step") => DiscountSpec::CurvesPerStep {
                curves_file: raw.curves_file.ok_or_else(|| {
                    "[discount]: curves_per_step requires `curves_file`".to_string()
                })?,
            },
            Some("derive_from_yield") => DiscountSpec::DeriveFromYield {
                rating: raw
                    .rating
                    .ok_or_else(|| "[discount]: derive_from_yield requires `rating`".to_string())?,
                asset_class: raw.asset_class.unwrap_or_else(default_asset_class),
                spread_bps: raw.spread_bps.unwrap_or(0.0),
                coupon_frequency: raw
                    .coupon_frequency
                    .unwrap_or_else(default_coupon_frequency),
            },
            Some("smith_wilson") => DiscountSpec::SmithWilson {
                curve_file: raw
                    .curve_file
                    .ok_or_else(|| "[discount]: smith_wilson requires `curve_file`".to_string())?,
                ufr: raw
                    .ufr
                    .ok_or_else(|| "[discount]: smith_wilson requires `ufr`".to_string())?,
                last_liquid_point_months: raw.last_liquid_point_months.ok_or_else(|| {
                    "[discount]: smith_wilson requires `last_liquid_point_months`".to_string()
                })?,
                convergence_period_months: raw.convergence_period_months.ok_or_else(|| {
                    "[discount]: smith_wilson requires `convergence_period_months`".to_string()
                })?,
                alpha: raw.alpha,
            },
            Some("nelson_siegel") => DiscountSpec::NelsonSiegel {
                curve_file: raw
                    .curve_file
                    .ok_or_else(|| "[discount]: nelson_siegel requires `curve_file`".to_string())?,
            },
            Some("nelson_siegel_svensson") => DiscountSpec::NelsonSiegelSvensson {
                curve_file: raw.curve_file.ok_or_else(|| {
                    "[discount]: nelson_siegel_svensson requires `curve_file`".to_string()
                })?,
            },
            Some("scenario_blend") => DiscountSpec::ScenarioBlend {
                blend: raw
                    .blend
                    .ok_or_else(|| "[discount]: scenario_blend requires `blend`".to_string())?,
            },
            Some("scenario_composite") => DiscountSpec::ScenarioComposite {
                curve_tenor_months: raw.curve_tenor_months.ok_or_else(|| {
                    "[discount]: scenario_composite requires `curve_tenor_months`".to_string()
                })?,
                spread_leg: raw.spread_leg.ok_or_else(|| {
                    "[discount]: scenario_composite requires `spread_leg`".to_string()
                })?,
            },
            Some("modulated_path") => DiscountSpec::ModulatedPath {
                current: raw
                    .current
                    .ok_or_else(|| "[discount]: modulated_path requires `current`".to_string())?,
                ultimate: raw
                    .ultimate
                    .ok_or_else(|| "[discount]: modulated_path requires `ultimate`".to_string())?,
                grading_months: raw.grading_months.ok_or_else(|| {
                    "[discount]: modulated_path requires `grading_months`".to_string()
                })?,
                signal: raw
                    .signal
                    .ok_or_else(|| "[discount]: modulated_path requires `signal`".to_string())?,
            },
            Some("named_composite") => DiscountSpec::NamedComposite {
                curve_tenor_months: raw.curve_tenor_months.ok_or_else(|| {
                    "[discount]: named_composite requires `curve_tenor_months`".to_string()
                })?,
                rating: raw
                    .rating
                    .ok_or_else(|| "[discount]: named_composite requires `rating`".to_string())?,
                asset_class: raw.asset_class.unwrap_or_else(default_asset_class),
                spread_bps: raw.spread_bps.unwrap_or(0.0),
            },
            Some(other) => return Err(format!("[discount]: unknown mode '{other}'")),
        };
        spec.validate()?;
        Ok(spec)
    }
}

impl From<DiscountSpec> for DiscountRaw {
    fn from(spec: DiscountSpec) -> Self {
        let mut raw = DiscountRaw {
            mode: None,
            rate: None,
            curve: None,
            curve_file: None,
            curves_file: None,
            rating: None,
            asset_class: None,
            spread_bps: None,
            coupon_frequency: None,
            ufr: None,
            last_liquid_point_months: None,
            convergence_period_months: None,
            alpha: None,
            blend: None,
            curve_tenor_months: None,
            spread_leg: None,
            current: None,
            ultimate: None,
            grading_months: None,
            signal: None,
        };
        match spec {
            DiscountSpec::Flat { rate } => raw.rate = Some(rate),
            DiscountSpec::ConstantCurve { curve } => {
                raw.mode = Some("constant_curve".into());
                raw.curve = Some(curve);
            }
            DiscountSpec::ConstantCurveFile { curve_file } => {
                raw.mode = Some("constant_curve".into());
                raw.curve_file = Some(curve_file);
            }
            DiscountSpec::CurvesPerStep { curves_file } => {
                raw.mode = Some("curves_per_step".into());
                raw.curves_file = Some(curves_file);
            }
            DiscountSpec::DeriveFromYield {
                rating,
                asset_class,
                spread_bps,
                coupon_frequency,
            } => {
                raw.mode = Some("derive_from_yield".into());
                raw.rating = Some(rating);
                raw.asset_class = Some(asset_class);
                raw.spread_bps = Some(spread_bps);
                raw.coupon_frequency = Some(coupon_frequency);
            }
            DiscountSpec::SmithWilson {
                curve_file,
                ufr,
                last_liquid_point_months,
                convergence_period_months,
                alpha,
            } => {
                raw.mode = Some("smith_wilson".into());
                raw.curve_file = Some(curve_file);
                raw.ufr = Some(ufr);
                raw.last_liquid_point_months = Some(last_liquid_point_months);
                raw.convergence_period_months = Some(convergence_period_months);
                raw.alpha = alpha;
            }
            DiscountSpec::NelsonSiegel { curve_file } => {
                raw.mode = Some("nelson_siegel".into());
                raw.curve_file = Some(curve_file);
            }
            DiscountSpec::NelsonSiegelSvensson { curve_file } => {
                raw.mode = Some("nelson_siegel_svensson".into());
                raw.curve_file = Some(curve_file);
            }
            DiscountSpec::ScenarioBlend { blend } => {
                raw.mode = Some("scenario_blend".into());
                raw.blend = Some(blend);
            }
            DiscountSpec::ScenarioComposite {
                curve_tenor_months,
                spread_leg,
            } => {
                raw.mode = Some("scenario_composite".into());
                raw.curve_tenor_months = Some(curve_tenor_months);
                raw.spread_leg = Some(spread_leg);
            }
            DiscountSpec::ModulatedPath {
                current,
                ultimate,
                grading_months,
                signal,
            } => {
                raw.mode = Some("modulated_path".into());
                raw.current = Some(current);
                raw.ultimate = Some(ultimate);
                raw.grading_months = Some(grading_months);
                raw.signal = Some(signal);
            }
            DiscountSpec::NamedComposite {
                curve_tenor_months,
                rating,
                asset_class,
                spread_bps,
            } => {
                raw.mode = Some("named_composite".into());
                raw.curve_tenor_months = Some(curve_tenor_months);
                raw.rating = Some(rating);
                raw.asset_class = Some(asset_class);
                raw.spread_bps = Some(spread_bps);
            }
        }
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discount_spec_flat_no_mode_key() {
        // Bare `rate = 0.045` (no mode) -> Flat, and round-trips without a mode key.
        let spec: DiscountSpec = toml::from_str("rate = 0.045").unwrap();
        assert_matches!(spec, DiscountSpec::Flat { rate } if (rate - 0.045).abs() < 1e-12);
        let back = toml::to_string(&spec).unwrap();
        assert!(back.contains("rate = 0.045"), "serialized: {back}");
        assert!(
            !back.contains("mode"),
            "Flat must not emit a mode key: {back}"
        );
    }

    #[test]
    fn discount_spec_constant_curve_inline() {
        let toml = r#"
            mode = "constant_curve"
            curve = [[12, 0.040], [60, 0.042], [120, 0.045]]
        "#;
        let spec: DiscountSpec = toml::from_str(toml).unwrap();
        match spec {
            DiscountSpec::ConstantCurve { curve } => {
                assert_eq!(curve.len(), 3);
                assert_eq!(curve[0], [12.0, 0.040]);
                assert_eq!(curve[2], [120.0, 0.045]);
            }
            other => panic!("expected ConstantCurve, got {other:?}"),
        }
    }

    #[test]
    fn discount_spec_constant_curve_file() {
        let toml = "mode = \"constant_curve\"\ncurve_file = \"curves/fv.csv\"";
        let spec: DiscountSpec = toml::from_str(toml).unwrap();
        assert_matches!(spec, DiscountSpec::ConstantCurveFile { curve_file } if curve_file == "curves/fv.csv");
    }

    #[test]
    fn scenario_blend_mode_round_trips() {
        let src = r#"
            mode = "scenario_blend"
            [blend]
            measure = "excess_over_govt"
            annualize = true
            [[blend.terms]]
            class = "long_inv_corp_bonds"
            govt = "long_govt_bonds"
            weight = 1.0
        "#;
        let spec: DiscountSpec = toml::from_str(src).expect("deserialize scenario_blend");
        match &spec {
            DiscountSpec::ScenarioBlend { blend } => {
                assert_eq!(blend.measure, crate::derived::BlendMeasure::ExcessOverGovt);
                assert_eq!(blend.terms.len(), 1);
                assert!(blend.annualize);
            }
            other => panic!("expected ScenarioBlend, got {other:?}"),
        }
        let back: DiscountSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{spec:?}"));
    }

    #[test]
    fn scenario_composite_mode_round_trips() {
        let src = r#"
            mode = "scenario_composite"
            curve_tenor_months = 120
            [spread_leg]
            measure = "excess_over_govt"
            annualize = true
            [[spread_leg.terms]]
            class = "long_inv_corp_bonds"
            govt = "long_govt_bonds"
            weight = 1.0
        "#;
        let spec: DiscountSpec = toml::from_str(src).expect("deserialize scenario_composite");
        match &spec {
            DiscountSpec::ScenarioComposite {
                curve_tenor_months,
                spread_leg,
            } => {
                assert_eq!(*curve_tenor_months, 120);
                assert_eq!(spread_leg.terms.len(), 1);
            }
            other => panic!("expected ScenarioComposite, got {other:?}"),
        }
        let back: DiscountSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{spec:?}"));
    }

    #[test]
    fn scenario_blend_structural_validation_is_wired() {
        // ExcessOverGovt term missing its `govt` benchmark → structural error
        // surfaced through DiscountSpec::validate at deserialize time.
        let src = r#"
            mode = "scenario_blend"
            [blend]
            measure = "excess_over_govt"
            [[blend.terms]]
            class = "long_inv_corp_bonds"
            weight = 1.0
        "#;
        assert!(toml::from_str::<DiscountSpec>(src).is_err());
    }

    #[test]
    fn modulated_path_mode_round_trips() {
        let src = r#"
            mode = "modulated_path"
            current = 0.015
            ultimate = 0.020
            grading_months = 60
            [signal]
            measure = "excess_over_govt"
            annualize = true
            [[signal.terms]]
            class = "short_inv_corp_bonds"
            govt = "short_govt_bonds"
            weight = 1.0
        "#;
        let spec: DiscountSpec = toml::from_str(src).expect("deserialize modulated_path");
        match &spec {
            DiscountSpec::ModulatedPath {
                current,
                ultimate,
                grading_months,
                signal,
            } => {
                assert!((*current - 0.015).abs() < 1e-12);
                assert!((*ultimate - 0.020).abs() < 1e-12);
                assert_eq!(*grading_months, 60);
                assert_eq!(signal.measure, BlendMeasure::ExcessOverGovt);
            }
            other => panic!("expected ModulatedPath, got {other:?}"),
        }
        let back: DiscountSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{spec:?}"));
    }

    #[test]
    fn modulated_path_signal_must_be_excess_over_govt() {
        // A total_return signal is not a spread-change signal → rejected.
        let src = r#"
            mode = "modulated_path"
            current = 0.015
            ultimate = 0.020
            grading_months = 60
            [signal]
            measure = "total_return"
            [[signal.terms]]
            class = "short_inv_corp_bonds"
            weight = 1.0
        "#;
        assert!(toml::from_str::<DiscountSpec>(src).is_err());
    }

    #[test]
    fn named_composite_mode_round_trips_and_carries_no_blend() {
        let src = r#"
            mode = "named_composite"
            curve_tenor_months = 120
            rating = "AAA"
            spread_bps = 65.0
        "#;
        let spec: DiscountSpec = toml::from_str(src).expect("deserialize named_composite");
        match &spec {
            DiscountSpec::NamedComposite {
                curve_tenor_months,
                rating,
                asset_class,
                spread_bps,
            } => {
                assert_eq!(*curve_tenor_months, 120);
                assert_eq!(rating, "AAA");
                assert_eq!(asset_class, "Corporate"); // default
                assert!((*spread_bps - 65.0).abs() < 1e-12);
            }
            other => panic!("expected NamedComposite, got {other:?}"),
        }
        let back: DiscountSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{spec:?}"));
    }

    #[test]
    fn discount_spec_curves_per_step() {
        let toml = "mode = \"curves_per_step\"\ncurves_file = \"curves/by_step.csv\"";
        let spec: DiscountSpec = toml::from_str(toml).unwrap();
        assert_matches!(spec, DiscountSpec::CurvesPerStep { curves_file } if curves_file == "curves/by_step.csv");
    }

    #[test]
    fn discount_spec_derive_from_yield_defaults() {
        // No asset_class, spread_bps, or coupon_frequency -> defaults
        // "Corporate", 0.0, and 2.
        let toml = "mode = \"derive_from_yield\"\nrating = \"A\"";
        let spec: DiscountSpec = toml::from_str(toml).unwrap();
        match spec {
            DiscountSpec::DeriveFromYield {
                rating,
                asset_class,
                spread_bps,
                coupon_frequency,
            } => {
                assert_eq!(rating, "A");
                assert_eq!(asset_class, "Corporate");
                assert_eq!(spread_bps, 0.0);
                assert_eq!(coupon_frequency, 2);
            }
            other => panic!("expected DeriveFromYield, got {other:?}"),
        }
    }

    #[test]
    fn discount_spec_derive_from_yield_asset_class_roundtrip() {
        // Explicit asset_class parses and round-trips through DiscountRaw.
        let toml = "mode = \"derive_from_yield\"\nrating = \"2\"\nasset_class = \"MBS\"\nspread_bps = 75.0";
        let spec: DiscountSpec = toml::from_str(toml).unwrap();
        match &spec {
            DiscountSpec::DeriveFromYield {
                rating,
                asset_class,
                ..
            } => {
                assert_eq!(rating, "2");
                assert_eq!(asset_class, "MBS");
            }
            other => panic!("expected DeriveFromYield, got {other:?}"),
        }
        let back = toml::to_string(&spec).unwrap();
        assert!(back.contains("asset_class = \"MBS\""), "serialized: {back}");
        // Empty asset_class is rejected.
        let bad = "mode = \"derive_from_yield\"\nrating = \"A\"\nasset_class = \"\"";
        assert!(toml::from_str::<DiscountSpec>(bad).is_err());
    }

    #[test]
    fn discount_spec_validation_rate_out_of_range() {
        assert!(DiscountSpec::Flat { rate: 1.5 }.validate().is_err());
        assert!(DiscountSpec::Flat { rate: -0.01 }.validate().is_err());
        assert!(DiscountSpec::Flat { rate: 0.045 }.validate().is_ok());
    }

    #[test]
    fn discount_spec_validation_empty_curve_nodes() {
        assert!(
            DiscountSpec::ConstantCurve { curve: vec![] }
                .validate()
                .is_err()
        );
    }

    #[test]
    fn discount_spec_validation_coupon_frequency_invalid() {
        let spec = DiscountSpec::DeriveFromYield {
            rating: "A".into(),
            asset_class: "Corporate".into(),
            spread_bps: 0.0,
            coupon_frequency: 5, // does not divide 12
        };
        assert!(spec.validate().is_err());
    }

    #[test]
    fn discount_spec_unknown_mode_errors() {
        let toml = "mode = \"nonsense\"\nrate = 0.04";
        assert!(toml::from_str::<DiscountSpec>(toml).is_err());
    }

    #[test]
    fn discount_spec_as_constant_discount_source() {
        use actuarial_math::interest::DiscountSource;
        // Inline ConstantCurve resolves to a Curve source with the same nodes.
        let spec = DiscountSpec::ConstantCurve {
            curve: vec![[12.0, 0.03], [120.0, 0.05]],
        };
        match spec.as_constant_discount_source() {
            Some(DiscountSource::Curve(c)) => {
                assert_eq!(c.nodes(), &[(12, 0.03), (120, 0.05)]);
            }
            other => panic!("expected Curve source, got {other:?}"),
        }
        // Flat and the IO/per-step/derived modes resolve to None (flat fallback).
        assert!(
            DiscountSpec::Flat { rate: 0.04 }
                .as_constant_discount_source()
                .is_none()
        );
        assert!(
            DiscountSpec::ConstantCurveFile {
                curve_file: "x.csv".into()
            }
            .as_constant_discount_source()
            .is_none()
        );
        assert!(
            DiscountSpec::DeriveFromYield {
                rating: "A".into(),
                asset_class: "Corporate".into(),
                spread_bps: 0.0,
                coupon_frequency: 2
            }
            .as_constant_discount_source()
            .is_none()
        );
    }

    #[test]
    fn discount_spec_as_derive_params() {
        let spec = DiscountSpec::DeriveFromYield {
            rating: "A".into(),
            asset_class: "Corporate".into(),
            spread_bps: 90.0,
            coupon_frequency: 2,
        };
        let p = spec.as_derive_params().expect("derive params");
        assert_eq!(p.rating, "A");
        assert_eq!(p.asset_class, "Corporate");
        assert_eq!(p.spread_bps, 90.0);
        assert_eq!(p.coupon_frequency, 2);
        // Non-derive specs yield None.
        assert!(
            DiscountSpec::Flat { rate: 0.04 }
                .as_derive_params()
                .is_none()
        );
        assert!(
            DiscountSpec::ConstantCurve {
                curve: vec![[12.0, 0.03]]
            }
            .as_derive_params()
            .is_none()
        );
    }

    #[test]
    fn discount_spec_scalar_rate_proxy() {
        assert_eq!(DiscountSpec::Flat { rate: 0.0425 }.scalar_rate(), 0.0425);
        // 120-month node is the proxy.
        let c = DiscountSpec::ConstantCurve {
            curve: vec![[12.0, 0.03], [120.0, 0.045], [360.0, 0.05]],
        };
        assert_eq!(c.scalar_rate(), 0.045);
        // No 120-month node -> first node.
        let c2 = DiscountSpec::ConstantCurve {
            curve: vec![[24.0, 0.031], [60.0, 0.04]],
        };
        assert_eq!(c2.scalar_rate(), 0.031);
        // Derived / file modes -> 0.0 sentinel.
        assert_eq!(
            DiscountSpec::DeriveFromYield {
                rating: "A".into(),
                asset_class: "Corporate".into(),
                spread_bps: 0.0,
                coupon_frequency: 2
            }
            .scalar_rate(),
            0.0
        );
    }

    // ---- esg-curve-construction S1 PR-3: Smith-Wilson / NS / NSS sources ----

    #[test]
    fn discount_spec_smith_wilson_roundtrip() {
        let toml = r#"
            mode = "smith_wilson"
            curve_file = "curves/liquid.csv"
            ufr = 0.036
            last_liquid_point_months = 240
            convergence_period_months = 480
        "#;
        let spec: DiscountSpec = toml::from_str(toml).unwrap();
        match &spec {
            DiscountSpec::SmithWilson {
                curve_file,
                ufr,
                last_liquid_point_months,
                convergence_period_months,
                alpha,
            } => {
                assert_eq!(curve_file, "curves/liquid.csv");
                assert_eq!(*ufr, 0.036);
                assert_eq!(*last_liquid_point_months, 240);
                assert_eq!(*convergence_period_months, 480);
                assert!(alpha.is_none());
            }
            other => panic!("expected SmithWilson, got {other:?}"),
        }
        assert_eq!(spec.mode_label(), "smith_wilson(ufr=0.036, llp=240mo)");
        assert_eq!(spec.scalar_rate(), 0.0);
        assert!(spec.as_constant_discount_source().is_none());
        // Round-trips through DiscountRaw with the mode key.
        let back = toml::to_string(&spec).unwrap();
        assert!(
            back.contains("mode = \"smith_wilson\""),
            "serialized: {back}"
        );
        assert!(back.contains("ufr = 0.036"), "serialized: {back}");
    }

    #[test]
    fn discount_spec_smith_wilson_requires_fields_and_validates() {
        // Missing ufr.
        let bad = "mode = \"smith_wilson\"\ncurve_file = \"c.csv\"\nlast_liquid_point_months = 240\nconvergence_period_months = 480";
        assert!(toml::from_str::<DiscountSpec>(bad).is_err());
        // Zero LLP rejected by validate.
        assert!(
            DiscountSpec::SmithWilson {
                curve_file: "c.csv".into(),
                ufr: 0.03,
                last_liquid_point_months: 0,
                convergence_period_months: 480,
                alpha: None,
            }
            .validate()
            .is_err()
        );
        // Non-positive alpha rejected.
        assert!(
            DiscountSpec::SmithWilson {
                curve_file: "c.csv".into(),
                ufr: 0.03,
                last_liquid_point_months: 240,
                convergence_period_months: 480,
                alpha: Some(0.0),
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn discount_spec_nelson_siegel_roundtrip() {
        for (mode, label_prefix) in [
            ("nelson_siegel", "nelson_siegel(curves/obs.csv)"),
            (
                "nelson_siegel_svensson",
                "nelson_siegel_svensson(curves/obs.csv)",
            ),
        ] {
            let toml = format!("mode = \"{mode}\"\ncurve_file = \"curves/obs.csv\"");
            let spec: DiscountSpec = toml::from_str(&toml).unwrap();
            assert_eq!(spec.mode_label(), label_prefix);
            assert_eq!(spec.scalar_rate(), 0.0);
            assert!(spec.as_constant_discount_source().is_none());
            let back = toml::to_string(&spec).unwrap();
            assert!(
                back.contains(&format!("mode = \"{mode}\"")),
                "serialized: {back}"
            );
        }
        // Missing curve_file rejected.
        assert!(toml::from_str::<DiscountSpec>("mode = \"nelson_siegel\"").is_err());
        // Empty curve_file rejected by validate.
        assert!(
            DiscountSpec::NelsonSiegel {
                curve_file: "  ".into()
            }
            .validate()
            .is_err()
        );
    }
}
