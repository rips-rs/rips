//! Earned-rate specification for a valuation basis (earned-rate feature).
//!
//! `EarnedRateSpec` is the `[earned_rate]` section of an `AssumptionBundle`.
//! It is the structural sibling of [`super::discount_spec::DiscountSpec`]: a
//! mode-tagged enum that round-trips through a flat [`EarnedRateRaw`] via
//! `#[serde(try_from / into)]`, with the `mode` key selecting the variant.
//!
//! Whether a basis *consumes* an earned rate is a property of the reserve
//! method (`ReserveRecipe::requires_earned_rate`, added in a later PR), not of
//! this section. When consumed:
//!
//! - **Outer loop** — `FromAssets` (the default) keeps the asset-portfolio
//!   earned rate; an explicit `Flat` / `Vector` substitutes a controlled path.
//! - **Inner loop (VM-20 NAER)** — the `Naer` variant maps onto the existing
//!   Phase-10 [`super::naer::NaerConfig`] + [`super::naer::compute_naer`]
//!   primitive (which correctly nets default + expense charges, VM-20 §7),
//!   using the new [`super::naer::ReinvestmentStrategy::TenorMatchedRollover`]
//!   path: new money at a yield-curve tenor + spread, graded over a
//!   configurable horizon. **The blend math is reused, not rebuilt** — see
//!   `spec/earned-rate/design.md` §0.
//!
//! # Backward compatibility
//!
//! A bare `[earned_rate]` table carrying only `flat = 0.052` (or `vector =
//! [...]`) with no `mode` key deserializes to `Flat` / `Vector`, matching the
//! legacy `EarnedRateConfig` shape. A `[earned_rate]` section with neither
//! `flat` nor `vector` and no `mode` is `FromAssets`.

use serde::{Deserialize, Serialize};

use super::assumption_bundle::Frequency;
use super::derived::GoesBlend;
use super::naer::{NaerConfig, ReinvestmentStrategy};

/// Where the NAER starting / gross portfolio yield comes from.
///
/// `Scalar` is a prescribed, audit-reproducible rate carried in the bundle.
/// `FromPortfolio` is resolved at each valuation firing to the block's
/// in-force asset earned rate (loan-excluded book yield) — that resolution is
/// wiring-layer work; this type only records the choice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GrossYieldSource {
    /// Prescribed annual gross yield (decimal).
    Scalar(f64),
    /// Resolve to the block's in-force earned rate at the firing month.
    FromPortfolio,
}

impl<'de> Deserialize<'de> for GrossYieldSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(f64),
            Str(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Num(n) => Ok(GrossYieldSource::Scalar(n)),
            Raw::Str(s) if s == "from_portfolio" => Ok(GrossYieldSource::FromPortfolio),
            Raw::Str(s) => Err(serde::de::Error::custom(format!(
                "gross_yield: expected a number or \"from_portfolio\", got {s:?}"
            ))),
        }
    }
}

impl Serialize for GrossYieldSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            GrossYieldSource::Scalar(n) => serializer.serialize_f64(*n),
            GrossYieldSource::FromPortfolio => serializer.serialize_str("from_portfolio"),
        }
    }
}

/// New-money proxy parameters for the NAER rollover.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMoneyParams {
    /// NAIC rating recorded for audit (motivates `spread_bps`). v1 applies a
    /// flat `spread_bps`; per-tenor graded spreads are deferred.
    pub rating: String,
    /// Tenor (months) of the new-money point on the scenario yield curve.
    pub tenor_months: u32,
    /// Flat additive spread over the tenor yield, in basis points.
    pub spread_bps: f64,
}

/// Linear-runoff grading parameters for the NAER blend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunoffParams {
    /// Months over which the portfolio grades from `gross_yield` to the
    /// new-money rate. Liability-duration-matched; must be > 0.
    pub horizon_months: u32,
}

/// Earned-rate specification for a valuation basis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "EarnedRateRaw", into = "EarnedRateRaw")]
pub enum EarnedRateSpec {
    /// Outer-loop default: the asset-portfolio earned rate (book yield,
    /// loan-excluded). Inner-loop degenerate case: start yield held flat.
    FromAssets,
    /// Explicit constant annual earned rate.
    Flat { rate: f64 },
    /// Explicit annual (or monthly) earned-rate path.
    Vector {
        rates: Vec<f64>,
        frequency: Frequency,
    },
    /// VM-20 NAER: maps onto the Phase-10 `NaerConfig` with the
    /// `TenorMatchedRollover` strategy.
    Naer {
        gross_yield: GrossYieldSource,
        default_charge: f64,
        expense_charge: f64,
        new_money: NewMoneyParams,
        runoff: RunoffParams,
    },
    /// Scenario-derived earned rate (derived-assumptions): a [`GoesBlend`] over
    /// the procured GOES columns, resolved per `(scenario, month)` and read from
    /// the month's `derived` slot at consumption — consistent with the scenario's
    /// own asset returns by construction. (Consumption wiring lands in PR-3b.)
    ScenarioBlend {
        /// The blend evaluated against each scenario month.
        blend: GoesBlend,
    },
}

impl EarnedRateSpec {
    /// Human-readable label for audit surfacing (`inspect`, manifest).
    pub fn mode_label(&self) -> String {
        match self {
            EarnedRateSpec::FromAssets => "from_assets".to_string(),
            EarnedRateSpec::Flat { rate } => format!("flat({rate})"),
            EarnedRateSpec::Vector { rates, frequency } => {
                let f = match frequency {
                    Frequency::Annual => "annual",
                    Frequency::Monthly => "monthly",
                };
                format!("vector[{}] ({f})", rates.len())
            }
            EarnedRateSpec::Naer {
                gross_yield,
                new_money,
                runoff,
                ..
            } => {
                let gy = match gross_yield {
                    GrossYieldSource::Scalar(r) => format!("{r}"),
                    GrossYieldSource::FromPortfolio => "portfolio".to_string(),
                };
                format!(
                    "naer(start={gy} → {} +{}bps @{}mo, runoff {}mo)",
                    new_money.rating,
                    new_money.spread_bps,
                    new_money.tenor_months,
                    runoff.horizon_months
                )
            }
            EarnedRateSpec::ScenarioBlend { blend } => {
                format!(
                    "scenario_blend({:?}, {} terms)",
                    blend.measure,
                    blend.terms.len()
                )
            }
        }
    }

    /// Representative scalar for the catalog list view. `Flat` returns its
    /// rate; `Vector` returns its first (current) rate; `FromAssets` / `Naer`
    /// return `0.0` (resolved per firing — no static scalar).
    pub fn scalar_rate(&self) -> f64 {
        match self {
            EarnedRateSpec::Flat { rate } => *rate,
            EarnedRateSpec::Vector { rates, .. } => rates.first().copied().unwrap_or(0.0),
            EarnedRateSpec::FromAssets
            | EarnedRateSpec::Naer { .. }
            | EarnedRateSpec::ScenarioBlend { .. } => 0.0,
        }
    }

    /// Resolve an explicit outer-loop earned rate for projection `month`
    /// (0-based). Returns `Some(annual_rate)` only for the controlled-path
    /// override variants (`Flat`, `Vector`); returns `None` for `FromAssets`
    /// (use the asset-portfolio earned rate) and for `Naer` (an inner-loop
    /// reserve construct, not an outer-loop override). `Vector` is indexed by
    /// the spec's frequency and clamped to its last entry past the horizon.
    pub fn outer_loop_rate(&self, month: u32) -> Option<f64> {
        match self {
            EarnedRateSpec::Flat { rate } => Some(*rate),
            EarnedRateSpec::Vector { rates, frequency } => {
                if rates.is_empty() {
                    return None;
                }
                let idx = match frequency {
                    Frequency::Annual => (month / 12) as usize,
                    Frequency::Monthly => month as usize,
                };
                Some(
                    rates
                        .get(idx)
                        .copied()
                        .unwrap_or_else(|| *rates.last().unwrap()),
                )
            }
            EarnedRateSpec::FromAssets
            | EarnedRateSpec::Naer { .. }
            | EarnedRateSpec::ScenarioBlend { .. } => None,
        }
    }

    /// The starting-yield source for the `Naer` variant; `None` otherwise.
    /// The wiring layer reads this to decide whether to use the prescribed
    /// scalar or fetch the block's in-force earned rate.
    pub fn gross_yield_source(&self) -> Option<GrossYieldSource> {
        match self {
            EarnedRateSpec::Naer { gross_yield, .. } => Some(*gross_yield),
            _ => None,
        }
    }

    /// Build the Phase-10 [`NaerConfig`] for the `Naer` variant, given the
    /// already-resolved gross yield (a prescribed scalar, or the block earned
    /// rate when the source is `FromPortfolio` — that resolution is the
    /// wiring layer's job). `None` for non-`Naer` variants.
    pub fn to_naer_config(&self, resolved_gross_yield: f64) -> Option<NaerConfig> {
        match self {
            EarnedRateSpec::Naer {
                default_charge,
                expense_charge,
                new_money,
                runoff,
                ..
            } => Some(NaerConfig {
                gross_yield: resolved_gross_yield,
                default_charge: *default_charge,
                expense_charge: *expense_charge,
                reinvestment_strategy: ReinvestmentStrategy::TenorMatchedRollover {
                    tenor_months: new_money.tenor_months,
                    spread_bps: new_money.spread_bps,
                    horizon_months: runoff.horizon_months,
                },
            }),
            _ => None,
        }
    }

    /// Validate the spec. Collects nothing — returns on the first problem,
    /// matching `DiscountSpec::validate`.
    pub fn validate(&self) -> Result<(), String> {
        let finite_nonneg = |label: &str, v: f64| -> Result<(), String> {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{label} {v} must be finite and non-negative"));
            }
            Ok(())
        };
        match self {
            EarnedRateSpec::FromAssets => {}
            EarnedRateSpec::Flat { rate } => {
                if !rate.is_finite() || *rate < 0.0 || *rate > 1.0 {
                    return Err(format!("earned_rate flat {rate} is outside [0.0, 1.0]"));
                }
            }
            EarnedRateSpec::Vector { rates, .. } => {
                if rates.is_empty() {
                    return Err("earned_rate vector must have at least one rate".into());
                }
                for r in rates {
                    if !r.is_finite() {
                        return Err("earned_rate vector: rates must be finite".into());
                    }
                }
            }
            EarnedRateSpec::Naer {
                gross_yield,
                default_charge,
                expense_charge,
                new_money,
                runoff,
            } => {
                if let GrossYieldSource::Scalar(g) = gross_yield {
                    finite_nonneg("naer gross_yield", *g)?;
                }
                finite_nonneg("naer default_charge", *default_charge)?;
                finite_nonneg("naer expense_charge", *expense_charge)?;
                if new_money.rating.trim().is_empty() {
                    return Err("naer new_money.rating must not be empty".into());
                }
                if new_money.tenor_months == 0 {
                    return Err("naer new_money.tenor_months must be > 0".into());
                }
                if !new_money.spread_bps.is_finite() {
                    return Err("naer new_money.spread_bps must be finite".into());
                }
                if runoff.horizon_months == 0 {
                    return Err("naer runoff.horizon_months must be > 0".into());
                }
            }
            // Structural blend validation only; column/tenor checks are engine-side
            // (PR-3b), where the GOES column catalog is available.
            EarnedRateSpec::ScenarioBlend { blend } => {
                blend
                    .validate()
                    .map_err(|e| format!("scenario_blend: {e}"))?;
            }
        }
        Ok(())
    }
}

/// Validate that a basis whose recipe sets `requires_earned_rate = true` has a
/// usable `[earned_rate]` section. Any `EarnedRateSpec` variant is usable — a
/// bare `FromAssets` is the degenerate "start yield held flat" case (REQ-044);
/// the only failure is a missing section. Returns a descriptive error naming
/// the basis and bundle. The engine binary calls this where the recipe and the
/// resolved basis bundle co-occur and emits a `validation_error` on `Err`
/// (wiring lands with the inner-loop consumption PR).
pub fn validate_earned_rate_requirement(
    requires_earned_rate: bool,
    basis_name: &str,
    bundle_id: &str,
    spec: Option<&EarnedRateSpec>,
) -> Result<(), String> {
    if requires_earned_rate && spec.is_none() {
        return Err(format!(
            "basis '{basis_name}' requires an earned rate (recipe.requires_earned_rate = \
             true) but its bundle '{bundle_id}' has no [earned_rate] section"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Raw representation for serde round-tripping of the `[earned_rate]` table.
// ---------------------------------------------------------------------------

/// Flat representation of every `[earned_rate]` field; `mode` selects the
/// variant on the way in (absent ⇒ legacy `flat`/`vector`/`FromAssets`), and
/// is emitted (except for the legacy-compatible variants) on the way out.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EarnedRateRaw {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flat: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vector: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vector_frequency: Option<Frequency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gross_yield: Option<GrossYieldSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_charge: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expense_charge: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    new_money: Option<NewMoneyParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runoff: Option<RunoffParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blend: Option<GoesBlend>,
}

impl TryFrom<EarnedRateRaw> for EarnedRateSpec {
    type Error = String;

    fn try_from(raw: EarnedRateRaw) -> Result<Self, Self::Error> {
        let present: [(&str, bool); 9] = [
            ("flat", raw.flat.is_some()),
            ("vector", raw.vector.is_some()),
            ("vector_frequency", raw.vector_frequency.is_some()),
            ("gross_yield", raw.gross_yield.is_some()),
            ("default_charge", raw.default_charge.is_some()),
            ("expense_charge", raw.expense_charge.is_some()),
            ("new_money", raw.new_money.is_some()),
            ("runoff", raw.runoff.is_some()),
            ("blend", raw.blend.is_some()),
        ];
        let allow = |ctx: &str, allowed: &[&str]| -> Result<(), String> {
            for &(name, set) in &present {
                if set && !allowed.contains(&name) {
                    return Err(format!(
                        "[earned_rate]: field `{name}` is not allowed in {ctx}"
                    ));
                }
            }
            Ok(())
        };

        let spec = match raw.mode.as_deref() {
            None => {
                // Legacy / implicit: flat → Flat, vector → Vector, else FromAssets.
                if raw.flat.is_some() && raw.vector.is_some() {
                    return Err(
                        "[earned_rate]: cannot specify both `flat` and `vector`".to_string()
                    );
                }
                if let Some(rate) = raw.flat {
                    allow("flat mode", &["flat"])?;
                    EarnedRateSpec::Flat { rate }
                } else if let Some(rates) = raw.vector {
                    allow("vector mode", &["vector", "vector_frequency"])?;
                    EarnedRateSpec::Vector {
                        rates,
                        frequency: raw.vector_frequency.unwrap_or_default(),
                    }
                } else {
                    allow("implicit from_assets mode", &[])?;
                    EarnedRateSpec::FromAssets
                }
            }
            Some("from_assets") => {
                allow("from_assets mode", &[])?;
                EarnedRateSpec::FromAssets
            }
            Some("flat") => {
                allow("flat mode", &["flat"])?;
                EarnedRateSpec::Flat {
                    rate: raw
                        .flat
                        .ok_or_else(|| "[earned_rate]: flat mode requires `flat`".to_string())?,
                }
            }
            Some("vector") => {
                allow("vector mode", &["vector", "vector_frequency"])?;
                EarnedRateSpec::Vector {
                    rates: raw.vector.ok_or_else(|| {
                        "[earned_rate]: vector mode requires `vector`".to_string()
                    })?,
                    frequency: raw.vector_frequency.unwrap_or_default(),
                }
            }
            Some("naer") => {
                allow(
                    "naer mode",
                    &[
                        "gross_yield",
                        "default_charge",
                        "expense_charge",
                        "new_money",
                        "runoff",
                    ],
                )?;
                EarnedRateSpec::Naer {
                    gross_yield: raw.gross_yield.ok_or_else(|| {
                        "[earned_rate]: naer mode requires `gross_yield`".to_string()
                    })?,
                    // allow-silent-default: optional NAER charge fields default to zero when omitted in TOML
                    default_charge: raw.default_charge.unwrap_or(0.0),
                    // allow-silent-default: optional NAER charge fields default to zero when omitted in TOML
                    expense_charge: raw.expense_charge.unwrap_or(0.0),
                    new_money: raw.new_money.ok_or_else(|| {
                        "[earned_rate]: naer mode requires `[earned_rate.new_money]`".to_string()
                    })?,
                    runoff: raw.runoff.ok_or_else(|| {
                        "[earned_rate]: naer mode requires `[earned_rate.runoff]`".to_string()
                    })?,
                }
            }
            Some("scenario_blend") => {
                allow("scenario_blend mode", &["blend"])?;
                EarnedRateSpec::ScenarioBlend {
                    blend: raw.blend.ok_or_else(|| {
                        "[earned_rate]: scenario_blend requires `blend`".to_string()
                    })?,
                }
            }
            Some(other) => return Err(format!("[earned_rate]: unknown mode '{other}'")),
        };
        spec.validate()?;
        Ok(spec)
    }
}

impl From<EarnedRateSpec> for EarnedRateRaw {
    fn from(spec: EarnedRateSpec) -> Self {
        let mut raw = EarnedRateRaw {
            mode: None,
            flat: None,
            vector: None,
            vector_frequency: None,
            gross_yield: None,
            default_charge: None,
            expense_charge: None,
            new_money: None,
            runoff: None,
            blend: None,
        };
        match spec {
            EarnedRateSpec::FromAssets => raw.mode = Some("from_assets".into()),
            EarnedRateSpec::Flat { rate } => raw.flat = Some(rate),
            EarnedRateSpec::Vector { rates, frequency } => {
                raw.mode = Some("vector".into());
                raw.vector = Some(rates);
                raw.vector_frequency = Some(frequency);
            }
            EarnedRateSpec::Naer {
                gross_yield,
                default_charge,
                expense_charge,
                new_money,
                runoff,
            } => {
                raw.mode = Some("naer".into());
                raw.gross_yield = Some(gross_yield);
                raw.default_charge = Some(default_charge);
                raw.expense_charge = Some(expense_charge);
                raw.new_money = Some(new_money);
                raw.runoff = Some(runoff);
            }
            EarnedRateSpec::ScenarioBlend { blend } => {
                raw.mode = Some("scenario_blend".into());
                raw.blend = Some(blend);
            }
        }
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naer::compute_naer;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

    #[test]
    fn implicit_flat_no_mode_key() {
        let spec: EarnedRateSpec = toml::from_str("flat = 0.052").unwrap();
        assert_matches!(spec, EarnedRateSpec::Flat { rate } if (rate - 0.052).abs() < 1e-12);
        // Round-trips without a mode key (legacy-compatible).
        let back = toml::to_string(&spec).unwrap();
        assert!(back.contains("flat = 0.052"), "serialized: {back}");
        assert!(
            !back.contains("mode"),
            "Flat must not emit a mode key: {back}"
        );
    }

    #[test]
    fn empty_section_is_from_assets() {
        let spec: EarnedRateSpec = toml::from_str("").unwrap();
        assert_matches!(spec, EarnedRateSpec::FromAssets);
        assert_eq!(spec.mode_label(), "from_assets");
    }

    #[test]
    fn scenario_blend_mode_round_trips() {
        // 40/40/20 short/int IG + HY total-return earned-rate blend.
        let src = r#"
            mode = "scenario_blend"
            [blend]
            measure = "total_return"
            [[blend.terms]]
            class = "short_inv_corp_bonds"
            weight = 0.4
            [[blend.terms]]
            class = "int_inv_corp_bonds"
            weight = 0.4
            [[blend.terms]]
            class = "high_yield_corp_bonds"
            weight = 0.2
        "#;
        let spec: EarnedRateSpec = toml::from_str(src).expect("deserialize scenario_blend");
        match &spec {
            EarnedRateSpec::ScenarioBlend { blend } => assert_eq!(blend.terms.len(), 3),
            other => panic!("expected ScenarioBlend, got {other:?}"),
        }
        // ScenarioBlend has no static scalar / outer-loop override (resolved per month).
        assert_eq!(spec.scalar_rate(), 0.0);
        assert_eq!(spec.outer_loop_rate(0), None);
        assert_eq!(spec.mode_label(), "scenario_blend(TotalReturn, 3 terms)");
        let back: EarnedRateSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(back, spec);
    }

    #[test]
    fn scenario_blend_structural_validation_is_wired() {
        // A `govt` benchmark on a non-spread (total_return) term → structural error.
        let src = r#"
            mode = "scenario_blend"
            [blend]
            measure = "total_return"
            [[blend.terms]]
            class = "large_cap"
            govt = "long_govt_bonds"
            weight = 1.0
        "#;
        assert!(toml::from_str::<EarnedRateSpec>(src).is_err());
    }

    #[test]
    fn implicit_vector_no_mode_key() {
        let spec: EarnedRateSpec =
            toml::from_str("vector = [0.05, 0.051, 0.052]\nvector_frequency = \"Annual\"").unwrap();
        match &spec {
            EarnedRateSpec::Vector { rates, frequency } => {
                assert_eq!(rates.len(), 3);
                assert_eq!(*frequency, Frequency::Annual);
            }
            other => panic!("expected Vector, got {other:?}"),
        }
        assert_eq!(spec.scalar_rate(), 0.05);
        assert_eq!(spec.mode_label(), "vector[3] (annual)");
    }

    #[test]
    fn naer_full_parse_and_label() {
        let toml = r#"
mode = "naer"
gross_yield = 0.052
default_charge = 0.0010
expense_charge = 0.0010
[new_money]
rating = "A"
tenor_months = 120
spread_bps = 90.0
[runoff]
horizon_months = 84
"#;
        let spec: EarnedRateSpec = toml::from_str(toml).unwrap();
        match &spec {
            EarnedRateSpec::Naer {
                gross_yield,
                default_charge,
                new_money,
                runoff,
                ..
            } => {
                assert_eq!(*gross_yield, GrossYieldSource::Scalar(0.052));
                assert!((*default_charge - 0.0010).abs() < 1e-12);
                assert_eq!(new_money.tenor_months, 120);
                assert_eq!(runoff.horizon_months, 84);
            }
            other => panic!("expected Naer, got {other:?}"),
        }
        assert_eq!(spec.scalar_rate(), 0.0); // resolved per firing
        assert!(spec.mode_label().starts_with("naer(start=0.052"));
    }

    #[test]
    fn naer_gross_yield_from_portfolio() {
        let toml = r#"
mode = "naer"
gross_yield = "from_portfolio"
[new_money]
rating = "A"
tenor_months = 120
spread_bps = 90.0
[runoff]
horizon_months = 84
"#;
        let spec: EarnedRateSpec = toml::from_str(toml).unwrap();
        assert_eq!(
            spec.gross_yield_source(),
            Some(GrossYieldSource::FromPortfolio)
        );
        // Charges default to 0 when omitted.
        assert_matches!(
            spec,
            EarnedRateSpec::Naer { default_charge, expense_charge, .. }
                if default_charge == 0.0 && expense_charge == 0.0
        );
    }

    #[test]
    fn naer_bad_gross_yield_string_errors() {
        let toml = r#"
mode = "naer"
gross_yield = "nonsense"
[new_money]
rating = "A"
tenor_months = 120
spread_bps = 90.0
[runoff]
horizon_months = 84
"#;
        assert!(toml::from_str::<EarnedRateSpec>(toml).is_err());
    }

    #[test]
    fn naer_missing_new_money_errors() {
        let toml = r#"
mode = "naer"
gross_yield = 0.05
[runoff]
horizon_months = 84
"#;
        assert!(toml::from_str::<EarnedRateSpec>(toml).is_err());
    }

    #[test]
    fn unknown_mode_errors() {
        assert!(toml::from_str::<EarnedRateSpec>("mode = \"bogus\"").is_err());
    }

    #[test]
    fn validation_rejects_bad_values() {
        assert!(EarnedRateSpec::Flat { rate: 1.5 }.validate().is_err());
        assert!(EarnedRateSpec::Flat { rate: -0.01 }.validate().is_err());
        assert!(
            EarnedRateSpec::Vector {
                rates: vec![],
                frequency: Frequency::Annual
            }
            .validate()
            .is_err()
        );
        let bad_tenor = EarnedRateSpec::Naer {
            gross_yield: GrossYieldSource::Scalar(0.05),
            default_charge: 0.001,
            expense_charge: 0.001,
            new_money: NewMoneyParams {
                rating: "A".into(),
                tenor_months: 0,
                spread_bps: 90.0,
            },
            runoff: RunoffParams { horizon_months: 84 },
        };
        assert!(bad_tenor.validate().is_err());
    }

    #[test]
    fn naer_round_trips_through_toml() {
        let spec = EarnedRateSpec::Naer {
            gross_yield: GrossYieldSource::Scalar(0.052),
            default_charge: 0.001,
            expense_charge: 0.001,
            new_money: NewMoneyParams {
                rating: "A".into(),
                tenor_months: 120,
                spread_bps: 90.0,
            },
            runoff: RunoffParams { horizon_months: 84 },
        };
        let toml = toml::to_string(&spec).unwrap();
        let parsed: EarnedRateSpec = toml::from_str(&toml).unwrap();
        assert_eq!(spec, parsed);
    }

    #[test]
    fn outer_loop_rate_resolution() {
        // Flat → constant every month.
        assert_eq!(
            EarnedRateSpec::Flat { rate: 0.052 }.outer_loop_rate(0),
            Some(0.052)
        );
        assert_eq!(
            EarnedRateSpec::Flat { rate: 0.052 }.outer_loop_rate(99),
            Some(0.052)
        );
        // Annual vector → indexed by policy year, clamped past the end.
        let v = EarnedRateSpec::Vector {
            rates: vec![0.05, 0.051, 0.052],
            frequency: Frequency::Annual,
        };
        assert_eq!(v.outer_loop_rate(0), Some(0.05)); // year 0
        assert_eq!(v.outer_loop_rate(13), Some(0.051)); // year 1
        assert_eq!(v.outer_loop_rate(600), Some(0.052)); // clamp to last
        // Monthly vector → indexed by month.
        let vm = EarnedRateSpec::Vector {
            rates: vec![0.05, 0.06],
            frequency: Frequency::Monthly,
        };
        assert_eq!(vm.outer_loop_rate(1), Some(0.06));
        // FromAssets / Naer → None (use asset model; Naer is inner-loop).
        assert_eq!(EarnedRateSpec::FromAssets.outer_loop_rate(0), None);
        let naer = EarnedRateSpec::Naer {
            gross_yield: GrossYieldSource::FromPortfolio,
            default_charge: 0.0,
            expense_charge: 0.0,
            new_money: NewMoneyParams {
                rating: "A".into(),
                tenor_months: 120,
                spread_bps: 90.0,
            },
            runoff: RunoffParams { horizon_months: 84 },
        };
        assert_eq!(naer.outer_loop_rate(0), None);
    }

    #[test]
    fn earned_rate_requirement_validation() {
        // requires=true + no section → error.
        assert!(validate_earned_rate_requirement(true, "statutory", "b1", None).is_err());
        // requires=true + any spec (even FromAssets) → ok.
        assert!(
            validate_earned_rate_requirement(
                true,
                "statutory",
                "b1",
                Some(&EarnedRateSpec::FromAssets)
            )
            .is_ok()
        );
        // requires=false → ok regardless of section presence.
        assert!(validate_earned_rate_requirement(false, "statutory", "b1", None).is_ok());
    }

    #[test]
    fn to_naer_config_matches_hand_computed_blend() {
        // spec → NaerConfig → compute_naer matches the hand-computed blend.
        let spec = EarnedRateSpec::Naer {
            gross_yield: GrossYieldSource::Scalar(0.05),
            default_charge: 0.001,
            expense_charge: 0.001,
            new_money: NewMoneyParams {
                rating: "A".into(),
                tenor_months: 120,
                spread_bps: 90.0,
            },
            runoff: RunoffParams { horizon_months: 84 },
        };
        let cfg = spec.to_naer_config(0.05).expect("naer config");
        let scenario = GeneratedScenario {
            scenario_index: 0,
            months: (0..200)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: 0.03,
                    credit_spread: 0.0,
                    yield_curve: vec![(12, 0.03), (120, 0.04), (360, 0.045)],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                })
                .collect(),
        };
        // month 0 → gross − charges = 0.05 − 0.002 = 0.048.
        assert!((compute_naer(&cfg, &scenario, 0) - 0.048).abs() < 1e-12);
        // month ≥ horizon → new_money − charges = (0.04 + 0.009) − 0.002 = 0.047.
        assert!((compute_naer(&cfg, &scenario, 84) - 0.047).abs() < 1e-12);
        // Non-Naer variants yield None.
        assert!(EarnedRateSpec::FromAssets.to_naer_config(0.05).is_none());
        assert!(
            EarnedRateSpec::Flat { rate: 0.05 }
                .to_naer_config(0.05)
                .is_none()
        );
    }

    #[test]
    fn rejects_conflicting_and_cross_mode_fields() {
        #[derive(Debug, Deserialize)]
        struct Doc {
            #[allow(dead_code)]
            earned_rate: EarnedRateSpec,
        }

        let cases = [
            // Implicit mode with both flat and vector
            "[earned_rate]\nflat = 0.05\nvector = [0.04, 0.05]\n",
            // Implicit mode with NAER fields (would previously silently degrade to FromAssets)
            "[earned_rate]\ngross_yield = 0.05\n",
            // Implicit mode with vector_frequency alone
            "[earned_rate]\nvector_frequency = \"monthly\"\n",
            // Explicit from_assets with flat rate
            "[earned_rate]\nmode = \"from_assets\"\nflat = 0.05\n",
            // Explicit flat with vector_frequency
            "[earned_rate]\nmode = \"flat\"\nflat = 0.05\nvector_frequency = \"monthly\"\n",
            // Explicit vector with flat
            "[earned_rate]\nmode = \"vector\"\nvector = [0.04]\nflat = 0.05\n",
            // Explicit naer with flat
            "[earned_rate]\nmode = \"naer\"\nflat = 0.05\ngross_yield = 0.05\n[earned_rate.new_money]\nrating = \"A\"\ntenor_months = 120\nspread_bps = 90.0\n[earned_rate.runoff]\nhorizon_months = 84\n",
        ];

        for (idx, src) in cases.iter().enumerate() {
            let res: Result<Doc, _> = toml::from_str(src);
            assert!(
                res.is_err(),
                "case {idx} should fail deserialization, got {res:?}:\n{src}"
            );
        }
    }
}
