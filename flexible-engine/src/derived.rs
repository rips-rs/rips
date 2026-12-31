//! Scenario-derived assumption primitive (`derived-assumptions` spec, PR-1).
//!
//! A [`GoesBlend`] expresses an assumption as a weighted blend of the procured
//! GOES asset-class returns — a *function of the scenario's own outputs* — so a
//! credit-spread-dependent assumption is consistent with the path by
//! construction rather than stamped flat (see
//! `docs/verification/goes_implied_credit_spread.md` for why that matters).
//!
//! This is the **pure** primitive: it carries no database or `insurance-core`
//! dependency (NFR-006). [`GoesBlend::eval`] takes a column accessor
//! `Fn(&str) -> Option<f64>` so the loader binds it to the GOES row's
//! `goes_column_value` while this crate stays DB-free. Bundle-section wiring,
//! `GeneratedMonth` stamping, and the `modulated_path` mode land in later PRs.
//!
//! Class/govt names are *base* names (e.g. `short_inv_corp_bonds`); the
//! evaluator appends `_price` / `_income` to address the GOES columns.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Which GOES-produced quantity a blend term reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlendMeasure {
    /// `price + income` — monthly total return.
    TotalReturn,
    /// `income` leg only — book-yield carry.
    Income,
    /// `corp.income − matched govt.income` — the implied credit spread.
    ExcessOverGovt,
}

/// One weighted term of a [`GoesBlend`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlendTerm {
    /// GOES asset-class base name, e.g. `"short_inv_corp_bonds"`.
    pub class: String,
    /// Government benchmark base name (e.g. `"short_govt_bonds"`). Required iff
    /// the blend's measure is [`BlendMeasure::ExcessOverGovt`]; forbidden
    /// otherwise (enforced by [`GoesBlend::validate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub govt: Option<String>,
    /// Weight applied to this term's leg.
    pub weight: f64,
}

/// A scenario-derived assumption: a weighted blend of GOES series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoesBlend {
    /// Which leg each term reads.
    pub measure: BlendMeasure,
    /// The weighted terms.
    pub terms: Vec<BlendTerm>,
    /// Multiply the result by 12 (monthly → annual). Set for income/spread
    /// *levels*; leave `false` for compounded total-return paths.
    #[serde(default)]
    pub annualize: bool,
}

/// Per-month distribution summary of a blend evaluated across scenarios
/// (derived-assumptions preview, REQ-050). Percentiles by nearest-rank; the CTE
/// figures are the adverse (upper) tail means — `cte90` = mean of the worst 10%,
/// `cte70` = mean of the worst 30% — matching the reserve-relevant read in
/// `docs/verification/goes_implied_credit_spread.md`.
#[derive(Debug, Clone, PartialEq)]
pub struct MonthStats {
    /// Projection month this summary is for.
    pub month: u32,
    /// Number of scenario samples.
    pub n: usize,
    pub p05: f64,
    pub p25: f64,
    pub p50: f64,
    pub p75: f64,
    pub p95: f64,
    pub p99: f64,
    /// Mean of the worst (highest) 30% of samples.
    pub cte70: f64,
    /// Mean of the worst (highest) 10% of samples.
    pub cte90: f64,
    /// Maximum sample.
    pub max: f64,
}

impl MonthStats {
    /// Summarize one month's per-scenario samples. Returns `None` if `samples`
    /// is empty or contains any non-finite (`NaN`/`±Inf`) value.
    pub fn from_samples(month: u32, samples: &[f64]) -> Option<MonthStats> {
        if samples.is_empty() || samples.iter().any(|x| !x.is_finite()) {
            return None;
        }
        let mut s = samples.to_vec();
        s.sort_by(f64::total_cmp);
        let n = s.len();
        let q = |p: f64| s[((p * (n as f64 - 1.0)).round() as usize).min(n - 1)];
        Some(MonthStats {
            month,
            n,
            p05: q(0.05),
            p25: q(0.25),
            p50: q(0.50),
            p75: q(0.75),
            p95: q(0.95),
            p99: q(0.99),
            cte70: actuarial_math::gpvad::discrete_cte_from_sorted_ascending(&s, 0.70),
            cte90: actuarial_math::gpvad::discrete_cte_from_sorted_ascending(&s, 0.90),
            max: *s.last().unwrap(),
        })
    }
}

/// A blend's distribution across scenarios, by month (derived-assumptions
/// preview). Authoring aid: lets a user see what a blend implies — especially in
/// the tail — before committing the weights.
#[derive(Debug, Clone, PartialEq)]
pub struct BlendPreview {
    /// One summary per requested month with samples.
    pub months: Vec<MonthStats>,
}

impl BlendPreview {
    /// Build from `(month, samples)` pairs (one sample per scenario). Months with
    /// no samples (or non-finite samples) are skipped; use
    /// [`Self::try_from_samples_by_month`] when non-finite samples must fail
    /// loudly.
    pub fn from_samples_by_month(by_month: &[(u32, Vec<f64>)]) -> BlendPreview {
        let months = by_month
            .iter()
            .filter_map(|(m, samples)| MonthStats::from_samples(*m, samples))
            .collect();
        BlendPreview { months }
    }

    /// Build from `(month, samples)` pairs, skipping empty months and failing
    /// loudly if any month contains a non-finite (`NaN`/`±Inf`) sample.
    pub fn try_from_samples_by_month(
        by_month: &[(u32, Vec<f64>)],
    ) -> Result<BlendPreview, BlendError> {
        let mut months = Vec::with_capacity(by_month.len());
        for (m, samples) in by_month {
            if samples.is_empty() {
                continue;
            }
            if let Some(&bad) = samples.iter().find(|x| !x.is_finite()) {
                return Err(BlendError::NonFiniteSample {
                    month: *m,
                    value: bad,
                });
            }
            if let Some(st) = MonthStats::from_samples(*m, samples) {
                months.push(st);
            }
        }
        Ok(BlendPreview { months })
    }
}

/// A non-fatal blend issue surfaced by [`GoesBlend::validate`].
#[derive(Debug, Clone, PartialEq)]
pub enum BlendWarning {
    /// A `TotalReturn` blend whose weights do not sum to 1.0 — allowed (a
    /// sub-unit weighting can be intentional) but worth surfacing.
    ReturnWeightsNotNormalized { sum: f64 },
}

/// A fatal blend configuration error.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum BlendError {
    /// The blend has no terms.
    #[error("blend has no terms")]
    Empty,
    /// A term weight is NaN or infinite.
    #[error("blend term '{class}' has a non-finite weight: {weight}")]
    NonFiniteWeight { class: String, weight: f64 },
    /// A level (`Income`/`ExcessOverGovt`) blend whose weights do not sum to 1.0.
    #[error("{measure:?} (level) blend weights must sum to 1.0, got {sum}")]
    WeightsNotNormalized { measure: BlendMeasure, sum: f64 },
    /// `ExcessOverGovt` term missing its `govt` benchmark.
    #[error("{measure:?} requires a `govt` benchmark on every term; '{class}' has none")]
    MissingGovt {
        measure: BlendMeasure,
        class: String,
    },
    /// A non-spread term carrying a `govt` benchmark.
    #[error("{measure:?} forbids a `govt` benchmark; '{class}' has '{govt}'")]
    UnexpectedGovt {
        measure: BlendMeasure,
        class: String,
        govt: String,
    },
    /// A preview sample for a month is NaN or infinite.
    #[error("month {month} contains a non-finite sample: {value}")]
    NonFiniteSample { month: u32, value: f64 },
}

/// Tolerance for the weights-sum-to-one check.
const WEIGHT_SUM_TOL: f64 = 1e-6;

const PRICE_SUFFIX: &str = "_price";
const INCOME_SUFFIX: &str = "_income";

fn price_col(base: &str) -> String {
    format!("{base}{PRICE_SUFFIX}")
}
fn income_col(base: &str) -> String {
    format!("{base}{INCOME_SUFFIX}")
}

/// Resolve a GOES column `{base}{suffix}` through `col` without heap allocation:
/// the column name is assembled in a stack buffer rather than via `format!`.
/// A name too long to fit cannot be a real GOES column, so it resolves to 0.0 —
/// consistent with [`GoesBlend::eval`]'s total (never-panics) semantics where an
/// unresolved column contributes 0.0. The longest GOES base name
/// (`international_diversified_equity`, 31) plus `_income` (7) is 38 bytes.
fn col_addr<F: Fn(&str) -> Option<f64>>(col: &F, base: &str, suffix: &str) -> f64 {
    let mut buf = [0u8; 64];
    let n = base.len() + suffix.len();
    if n > buf.len() {
        return 0.0;
    }
    buf[..base.len()].copy_from_slice(base.as_bytes());
    buf[base.len()..n].copy_from_slice(suffix.as_bytes());
    // `base` and `suffix` are valid UTF-8, so their concatenation is too; the
    // check is cheap insurance that keeps this `unsafe`-free.
    match std::str::from_utf8(&buf[..n]) {
        Ok(name) => col(name).unwrap_or(0.0),
        Err(_) => 0.0,
    }
}

impl GoesBlend {
    /// Evaluate the blend against a single scenario row, addressed through a
    /// column accessor (a GOES column base+suffix → value). Total (never
    /// panics): an unresolved column contributes 0.0 — call [`Self::validate`]
    /// first to reject typos and measure/`govt` mismatches.
    pub fn eval<F>(&self, col: F) -> f64
    where
        F: Fn(&str) -> Option<f64>,
    {
        let k = if self.annualize { 12.0 } else { 1.0 };
        let get = |base: &str, suffix: &str| col_addr(&col, base, suffix);
        let sum: f64 = self
            .terms
            .iter()
            .map(|t| {
                let leg = match self.measure {
                    BlendMeasure::TotalReturn => {
                        get(&t.class, PRICE_SUFFIX) + get(&t.class, INCOME_SUFFIX)
                    }
                    BlendMeasure::Income => get(&t.class, INCOME_SUFFIX),
                    BlendMeasure::ExcessOverGovt => {
                        let govt = t.govt.as_deref().unwrap_or_default();
                        get(&t.class, INCOME_SUFFIX) - get(govt, INCOME_SUFFIX)
                    }
                };
                t.weight * leg
            })
            .sum();
        k * sum
    }

    /// Every GOES column name this blend will address, for engine-side
    /// existence validation (the pure layer cannot see the GOES column
    /// catalog). Mirrors the columns [`Self::eval`] reads per measure.
    pub fn required_columns(&self) -> Vec<String> {
        let mut cols = Vec::new();
        for t in &self.terms {
            match self.measure {
                BlendMeasure::TotalReturn => {
                    cols.push(price_col(&t.class));
                    cols.push(income_col(&t.class));
                }
                BlendMeasure::Income => cols.push(income_col(&t.class)),
                BlendMeasure::ExcessOverGovt => {
                    cols.push(income_col(&t.class));
                    if let Some(govt) = &t.govt {
                        cols.push(income_col(govt));
                    }
                }
            }
        }
        cols
    }

    /// Validate structure and weights. Returns non-fatal warnings on success.
    ///
    /// - empty / non-finite weights → error;
    /// - measure ↔ `govt` consistency (REQ-003/042) → error;
    /// - weights must sum to 1.0 for level blends (`Income`/`ExcessOverGovt`)
    ///   → error; for `TotalReturn` → warning.
    pub fn validate(&self) -> Result<Vec<BlendWarning>, BlendError> {
        if self.terms.is_empty() {
            return Err(BlendError::Empty);
        }
        for t in &self.terms {
            if !t.weight.is_finite() {
                return Err(BlendError::NonFiniteWeight {
                    class: t.class.clone(),
                    weight: t.weight,
                });
            }
            match (self.measure, &t.govt) {
                (BlendMeasure::ExcessOverGovt, None) => {
                    return Err(BlendError::MissingGovt {
                        measure: self.measure,
                        class: t.class.clone(),
                    });
                }
                (BlendMeasure::TotalReturn | BlendMeasure::Income, Some(govt)) => {
                    return Err(BlendError::UnexpectedGovt {
                        measure: self.measure,
                        class: t.class.clone(),
                        govt: govt.clone(),
                    });
                }
                _ => {}
            }
        }
        let sum: f64 = self.terms.iter().map(|t| t.weight).sum();
        let mut warnings = Vec::new();
        if !sum.is_finite() || (sum - 1.0).abs() > WEIGHT_SUM_TOL {
            match self.measure {
                BlendMeasure::Income | BlendMeasure::ExcessOverGovt => {
                    return Err(BlendError::WeightsNotNormalized {
                        measure: self.measure,
                        sum,
                    });
                }
                BlendMeasure::TotalReturn => {
                    warnings.push(BlendWarning::ReturnWeightsNotNormalized { sum });
                }
            }
        }
        Ok(warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Build a column accessor from `(column, value)` pairs.
    fn cols(pairs: &[(&str, f64)]) -> impl Fn(&str) -> Option<f64> + use<> {
        let map: HashMap<String, f64> = pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        move |c: &str| map.get(c).copied()
    }

    fn term(class: &str, weight: f64) -> BlendTerm {
        BlendTerm {
            class: class.into(),
            govt: None,
            weight,
        }
    }
    fn excess_term(class: &str, govt: &str, weight: f64) -> BlendTerm {
        BlendTerm {
            class: class.into(),
            govt: Some(govt.into()),
            weight,
        }
    }

    #[test]
    fn total_return_sums_price_plus_income() {
        let b = GoesBlend {
            measure: BlendMeasure::TotalReturn,
            terms: vec![term("large_cap", 1.0)],
            annualize: false,
        };
        let v = b.eval(cols(&[
            ("large_cap_price", 0.02),
            ("large_cap_income", 0.003),
        ]));
        assert!((v - 0.023).abs() < 1e-12);
    }

    #[test]
    fn income_only_ignores_price() {
        let b = GoesBlend {
            measure: BlendMeasure::Income,
            terms: vec![term("long_inv_corp_bonds", 1.0)],
            annualize: false,
        };
        let v = b.eval(cols(&[
            ("long_inv_corp_bonds_price", -0.048),
            ("long_inv_corp_bonds_income", 0.0048),
        ]));
        assert!((v - 0.0048).abs() < 1e-12);
    }

    #[test]
    fn excess_subtracts_matched_govt() {
        let b = GoesBlend {
            measure: BlendMeasure::ExcessOverGovt,
            terms: vec![excess_term("long_inv_corp_bonds", "long_govt_bonds", 1.0)],
            annualize: true,
        };
        // (0.0048 - 0.0038) * 12 = 0.012 (≈ 120 bps), matches the §8 t=1 read.
        let v = b.eval(cols(&[
            ("long_inv_corp_bonds_income", 0.0048),
            ("long_govt_bonds_income", 0.0038),
        ]));
        assert!((v - 0.012).abs() < 1e-12, "got {v}");
    }

    #[test]
    fn annualize_scales_by_12() {
        let terms = vec![term("x", 1.0)];
        let monthly = GoesBlend {
            measure: BlendMeasure::Income,
            terms: terms.clone(),
            annualize: false,
        };
        let annual = GoesBlend {
            measure: BlendMeasure::Income,
            terms,
            annualize: true,
        };
        let c = cols(&[("x_income", 0.005)]);
        assert!((annual.eval(&c) - 12.0 * monthly.eval(&c)).abs() < 1e-12);
    }

    #[test]
    fn weights_blend_linearly() {
        // 40/40/20 short/int IG + HY income blend.
        let b = GoesBlend {
            measure: BlendMeasure::Income,
            terms: vec![
                term("short_inv_corp_bonds", 0.4),
                term("int_inv_corp_bonds", 0.4),
                term("high_yield_corp_bonds", 0.2),
            ],
            annualize: false,
        };
        let v = b.eval(cols(&[
            ("short_inv_corp_bonds_income", 0.003),
            ("int_inv_corp_bonds_income", 0.004),
            ("high_yield_corp_bonds_income", 0.007),
        ]));
        // 0.4*0.003 + 0.4*0.004 + 0.2*0.007 = 0.0042
        assert!((v - 0.0042).abs() < 1e-12, "got {v}");
    }

    #[test]
    fn unresolved_column_contributes_zero() {
        let b = GoesBlend {
            measure: BlendMeasure::TotalReturn,
            terms: vec![term("missing", 1.0)],
            annualize: false,
        };
        assert_eq!(b.eval(cols(&[])), 0.0);
    }

    #[test]
    fn excess_requires_govt() {
        let b = GoesBlend {
            measure: BlendMeasure::ExcessOverGovt,
            terms: vec![term("long_inv_corp_bonds", 1.0)], // no govt
            annualize: true,
        };
        assert_matches!(b.validate(), Err(BlendError::MissingGovt { .. }));
    }

    #[test]
    fn return_forbids_govt() {
        let b = GoesBlend {
            measure: BlendMeasure::TotalReturn,
            terms: vec![excess_term("large_cap", "long_govt_bonds", 1.0)],
            annualize: false,
        };
        assert_matches!(b.validate(), Err(BlendError::UnexpectedGovt { .. }));
    }

    #[test]
    fn level_blend_weights_must_sum_to_one() {
        let b = GoesBlend {
            measure: BlendMeasure::Income,
            terms: vec![term("a", 0.4), term("b", 0.4)], // sums to 0.8
            annualize: false,
        };
        assert_matches!(b.validate(), Err(BlendError::WeightsNotNormalized { .. }));
    }

    #[test]
    fn return_blend_weights_warn_not_error() {
        let b = GoesBlend {
            measure: BlendMeasure::TotalReturn,
            terms: vec![term("a", 0.5)], // sums to 0.5
            annualize: false,
        };
        let warnings = b
            .validate()
            .expect("return blend underweight is a warning, not an error");
        assert_eq!(
            warnings,
            vec![BlendWarning::ReturnWeightsNotNormalized { sum: 0.5 }]
        );
    }

    #[test]
    fn month_stats_quantiles_and_cte() {
        // Samples 0..100 (100 values) — clean nearest-rank quantiles.
        let samples: Vec<f64> = (0..100).map(|i| i as f64).collect();
        let st = MonthStats::from_samples(7, &samples).unwrap();
        assert_eq!(st.month, 7);
        assert_eq!(st.n, 100);
        assert_eq!(st.max, 99.0);
        // nearest-rank: idx = round(p*99).
        assert_eq!(st.p50, 50.0); // round(49.5)=50
        assert_eq!(st.p95, 94.0); // round(94.05)=94
        assert_eq!(st.p99, 98.0); // round(98.01)=98
        // CTE90 = mean of worst 10% (90..=99) = 94.5; CTE70 = mean of 70..=99 = 84.5.
        assert!((st.cte90 - 94.5).abs() < 1e-9);
        assert!((st.cte70 - 84.5).abs() < 1e-9);
    }

    #[test]
    fn blend_preview_skips_empty_months() {
        let preview = BlendPreview::from_samples_by_month(&[(1, vec![1.0, 2.0, 3.0]), (2, vec![])]);
        assert_eq!(preview.months.len(), 1);
        assert_eq!(preview.months[0].month, 1);
    }

    #[test]
    fn empty_samples_yield_no_stats() {
        assert!(MonthStats::from_samples(0, &[]).is_none());
    }

    #[test]
    fn required_columns_match_measure() {
        let total = GoesBlend {
            measure: BlendMeasure::TotalReturn,
            terms: vec![term("large_cap", 1.0)],
            annualize: false,
        };
        assert_eq!(
            total.required_columns(),
            vec!["large_cap_price", "large_cap_income"]
        );

        let excess = GoesBlend {
            measure: BlendMeasure::ExcessOverGovt,
            terms: vec![excess_term("long_inv_corp_bonds", "long_govt_bonds", 1.0)],
            annualize: true,
        };
        assert_eq!(
            excess.required_columns(),
            vec!["long_inv_corp_bonds_income", "long_govt_bonds_income"]
        );
    }

    #[test]
    fn valid_normalized_level_blend_has_no_warnings() {
        let b = GoesBlend {
            measure: BlendMeasure::ExcessOverGovt,
            terms: vec![excess_term("long_inv_corp_bonds", "long_govt_bonds", 1.0)],
            annualize: true,
        };
        assert_eq!(b.validate(), Ok(vec![]));
    }

    #[test]
    fn empty_and_non_finite_are_errors() {
        let empty = GoesBlend {
            measure: BlendMeasure::Income,
            terms: vec![],
            annualize: false,
        };
        assert_eq!(empty.validate(), Err(BlendError::Empty));

        let nan = GoesBlend {
            measure: BlendMeasure::Income,
            terms: vec![term("a", f64::NAN)],
            annualize: false,
        };
        assert_matches!(nan.validate(), Err(BlendError::NonFiniteWeight { .. }));
    }

    #[test]
    fn serde_round_trips_via_toml() {
        let toml_src = r#"
            measure = "excess_over_govt"
            annualize = true
            [[terms]]
            class = "long_inv_corp_bonds"
            govt = "long_govt_bonds"
            weight = 1.0
        "#;
        let b: GoesBlend = toml::from_str(toml_src).expect("deserialize");
        assert_eq!(b.measure, BlendMeasure::ExcessOverGovt);
        assert!(b.annualize);
        assert_eq!(b.terms.len(), 1);
        assert_eq!(b.terms[0].govt.as_deref(), Some("long_govt_bonds"));
    }

    #[test]
    fn month_stats_and_preview_reject_non_finite_samples() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                MonthStats::from_samples(12, &[0.02, bad, 0.04]).is_none(),
                "MonthStats::from_samples must reject non-finite sample {bad}"
            );
            let err = BlendPreview::try_from_samples_by_month(&[
                (1, vec![0.02, 0.03]),
                (12, vec![0.02, bad, 0.04]),
            ])
            .unwrap_err();
            assert_matches!(err, BlendError::NonFiniteSample { month: 12, .. });
        }
        let ok =
            BlendPreview::try_from_samples_by_month(&[(1, vec![0.01, 0.02, 0.03]), (2, vec![])])
                .unwrap();
        assert_eq!(ok.months.len(), 1);
        assert_eq!(ok.months[0].month, 1);

        // Overflowing finite weights sum to +inf → must error.
        let overflow = GoesBlend {
            measure: BlendMeasure::Income,
            terms: vec![term("a", f64::MAX), term("b", f64::MAX)],
            annualize: false,
        };
        assert_matches!(
            overflow.validate(),
            Err(BlendError::WeightsNotNormalized { .. })
        );
    }
}
