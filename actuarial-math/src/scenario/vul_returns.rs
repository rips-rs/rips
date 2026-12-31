//! Separate-account return assumptions: per-asset-class returns with
//! allocation weights.
//!
//! Lifted out of `flexible` by `spec/separate-flexible-crate` Task 3, and the
//! one inversion in that spec flagged as possibly needing a type split. It did
//! not: the type is exactly what the spec's first branch describes — a map of
//! `AssetClass` to a return model, with arithmetic over it and no UL-only
//! fields. So it moves whole rather than being carved up.
//!
//! The dependency was pointing the wrong way. `scenario` *builds* these —
//! `equity_classes::scenario_to_vul_returns` is the constructor — while
//! `flexible` only stores one on `FlexibleAssumptions` and asks it for a monthly
//! return. The producer now owns the type and the consumer imports it.
//!
//! The `Vul` in the name records which product line drove the design, not a
//! dependency on it. Renaming a public type is churn this refactor does not
//! need, so it keeps the name it has.

use std::collections::HashMap;
use std::sync::Arc;

use super::AssetClass;
use crate::{ActuarialError, ActuarialResult};

/// Per-scenario monthly return series across all [`AssetClass`] variants,
/// extracted once per scenario and shared across policies via `Arc`.
///
/// Replaces per-policy `HashMap<AssetClass, Vec<f64>>` cloning in multi-scenario
/// VUL/VA sweeps with O(1) `Arc::clone` and dense array indexing.
#[derive(Debug, Clone)]
pub struct ScenarioReturnSeries {
    series: [Option<Vec<f64>>; AssetClass::COUNT],
}

impl ScenarioReturnSeries {
    /// Construct from a pre-populated array indexed by [`AssetClass::index`].
    pub fn from_array(series: [Option<Vec<f64>>; AssetClass::COUNT]) -> Self {
        Self { series }
    }

    /// Borrow the monthly return series for `class`, if present in this scenario.
    #[inline]
    pub fn get(&self, class: AssetClass) -> Option<&[f64]> {
        self.series[class.index()].as_deref()
    }

    /// Borrow the monthly return series by dense class index (`0..AssetClass::COUNT`).
    #[inline]
    pub fn get_by_index(&self, idx: usize) -> Option<&[f64]> {
        self.series[idx].as_deref()
    }
}

/// VUL return assumptions: per-asset-class returns with allocation weights.
///
/// The engine computes the weighted gross return each period:
/// `gross_return = sum(allocation_i × return_i)`
/// (before M&E and fund expenses, which the product step deducts separately).
///
/// For deterministic projections, use flat annual returns per class.
/// For stochastic projections, use per-period return series (scenarios).
#[derive(Debug, Clone)]
pub enum VulReturnAssumption {
    /// Flat annual return per asset class (deterministic).
    /// The engine converts to monthly and applies each period.
    Deterministic {
        /// Allocation to each asset class (values must sum to 1.0).
        allocations: HashMap<AssetClass, f64>,
        /// Annual gross return per asset class (before M&E and fund expenses).
        returns: HashMap<AssetClass, f64>,
    },
    /// Per-period return series per asset class (stochastic / scenario).
    /// Each series is indexed by policy month (0-indexed).
    Scenario {
        /// Allocation to each asset class (values must sum to 1.0).
        allocations: HashMap<AssetClass, f64>,
        /// Monthly return series per asset class. Each entry at index `i`
        /// is the gross return for policy month `i+1`.
        return_series: HashMap<AssetClass, Vec<f64>>,
    },
    /// Per-period return series shared across all policies in a scenario via
    /// [`Arc<ScenarioReturnSeries>`], with dense allocation weights for zero-hash
    /// weighted-return evaluation.
    SharedScenario {
        /// Allocation to each asset class (values must sum to 1.0).
        allocations: HashMap<AssetClass, f64>,
        /// Dense allocation weights indexed by [`AssetClass::index`].
        alloc_array: [f64; AssetClass::COUNT],
        /// Shared per-scenario return series extracted once per scenario.
        series: Arc<ScenarioReturnSeries>,
        /// Zero-based leading policy-month offset for seasoned in-force policies
        /// (`start_policy_month.saturating_sub(1)`): `policy_month` maps to
        /// `series[policy_month - 1 - month_offset]`. Zero for at-issue policies.
        month_offset: u32,
    },
    /// A scenario path already weighted across classes: entry `i` is
    /// `Σ allocation × return` for policy month `i+1`, summed in
    /// [`AssetClass::ALL`] order. The UL stochastic inner loop builds one per
    /// (policy, scenario) and only ever asks for the weighted return, so it
    /// keeps no per-class series. Per-class consumers (the deferred-annuity
    /// march) never receive one.
    Blended {
        /// The policy's allocation, shared across its scenarios.
        allocations: Arc<HashMap<AssetClass, f64>>,
        /// Weighted monthly return per policy month.
        monthly: Vec<f64>,
    },
}

impl VulReturnAssumption {
    /// Compute the weighted gross monthly return for a given policy month.
    ///
    /// Iterates in fixed [`AssetClass::ALL`] order so floating-point summation
    /// is deterministic across runs. Returns `Err(ActuarialError::MissingData)`
    /// when a non-zero allocated asset class is absent or its series is shorter
    /// than `policy_month`, and `Err(ActuarialError::Validation)` on non-finite
    /// allocations/returns or annual returns `< -1.0`.
    pub fn weighted_monthly_return(&self, policy_month: u32) -> ActuarialResult<f64> {
        match self {
            VulReturnAssumption::Deterministic {
                allocations,
                returns,
            } => {
                let mut weighted = 0.0;
                for class in AssetClass::ALL {
                    let Some(&alloc) = allocations.get(&class) else {
                        continue;
                    };
                    if !alloc.is_finite() {
                        return Err(ActuarialError::Validation(format!(
                            "non-finite allocation ({alloc}) for {class:?} at policy_month {policy_month}"
                        )));
                    }
                    if alloc == 0.0 {
                        continue;
                    }
                    let annual = returns.get(&class).copied().ok_or_else(|| {
                        ActuarialError::MissingData(format!(
                            "missing deterministic return for allocated asset class {class:?} \
                             at policy_month {policy_month}"
                        ))
                    })?;
                    if !annual.is_finite() || annual < -1.0 {
                        return Err(ActuarialError::Validation(format!(
                            "invalid deterministic annual return ({annual}) for {class:?} \
                             at policy_month {policy_month} (must be finite and >= -1.0)"
                        )));
                    }
                    let monthly = if annual == 0.0 {
                        0.0
                    } else {
                        crate::common::det_math::compound_monthly_rate(annual)
                    };
                    weighted += alloc * monthly;
                }
                Ok(weighted)
            }
            VulReturnAssumption::Scenario {
                allocations,
                return_series,
            } => {
                let idx = policy_month.saturating_sub(1) as usize;
                let mut weighted = 0.0;
                for class in AssetClass::ALL {
                    let Some(&alloc) = allocations.get(&class) else {
                        continue;
                    };
                    if !alloc.is_finite() {
                        return Err(ActuarialError::Validation(format!(
                            "non-finite allocation ({alloc}) for {class:?} at policy_month {policy_month}"
                        )));
                    }
                    if alloc == 0.0 {
                        continue;
                    }
                    let series = return_series.get(&class).ok_or_else(|| {
                        ActuarialError::MissingData(format!(
                            "scenario return series missing allocated asset class {class:?}"
                        ))
                    })?;
                    let monthly = series.get(idx).copied().ok_or_else(|| {
                        ActuarialError::MissingData(format!(
                            "scenario return series for {class:?} has {} months, \
                             shorter than policy_month {policy_month}",
                            series.len()
                        ))
                    })?;
                    if !monthly.is_finite() {
                        return Err(ActuarialError::Validation(format!(
                            "non-finite scenario monthly return ({monthly}) for {class:?} \
                             at policy_month {policy_month}"
                        )));
                    }
                    weighted += alloc * monthly;
                }
                Ok(weighted)
            }
            VulReturnAssumption::SharedScenario {
                alloc_array,
                series,
                month_offset,
                ..
            } => {
                let raw_idx = policy_month.saturating_sub(1);
                let idx = raw_idx.checked_sub(*month_offset).ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "shared scenario lookup at policy_month {policy_month} precedes \
                         month_offset {month_offset}"
                    ))
                })? as usize;
                let mut weighted = 0.0;
                for (i, &alloc) in alloc_array.iter().enumerate() {
                    if !alloc.is_finite() {
                        return Err(ActuarialError::Validation(format!(
                            "non-finite allocation ({alloc}) for {:?} at policy_month {policy_month}",
                            AssetClass::ALL[i]
                        )));
                    }
                    if alloc == 0.0 {
                        continue;
                    }
                    let class = AssetClass::ALL[i];
                    let s = series.get_by_index(i).ok_or_else(|| {
                        ActuarialError::MissingData(format!(
                            "shared scenario return series missing allocated asset class {class:?}"
                        ))
                    })?;
                    let monthly = s.get(idx).copied().ok_or_else(|| {
                        ActuarialError::MissingData(format!(
                            "shared scenario return series for {class:?} has {} months, \
                             shorter than policy_month {policy_month}",
                            s.len()
                        ))
                    })?;
                    if !monthly.is_finite() {
                        return Err(ActuarialError::Validation(format!(
                            "non-finite shared scenario monthly return ({monthly}) for {class:?} \
                             at policy_month {policy_month}"
                        )));
                    }
                    weighted += alloc * monthly;
                }
                Ok(weighted)
            }
            VulReturnAssumption::Blended { monthly, .. } => {
                let idx = policy_month.saturating_sub(1) as usize;
                let r = monthly.get(idx).copied().ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "blended return series has {} months, shorter than policy_month {policy_month}",
                        monthly.len()
                    ))
                })?;
                if !r.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "non-finite blended monthly return ({r}) at policy_month {policy_month}"
                    )));
                }
                Ok(r)
            }
        }
    }

    /// Get the allocations map.
    pub fn allocations(&self) -> &HashMap<AssetClass, f64> {
        match self {
            VulReturnAssumption::Deterministic { allocations, .. } => allocations,
            VulReturnAssumption::Scenario { allocations, .. } => allocations,
            VulReturnAssumption::SharedScenario { allocations, .. } => allocations,
            VulReturnAssumption::Blended { allocations, .. } => allocations,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weighted_monthly_return_rejects_missing_class_short_series_and_non_finite() {
        let det_missing = VulReturnAssumption::Deterministic {
            allocations: HashMap::from([(AssetClass::Equity, 0.6), (AssetClass::FixedIncome, 0.4)]),
            returns: HashMap::from([(AssetClass::Equity, 0.08)]),
        };
        assert!(matches!(
            det_missing.weighted_monthly_return(1),
            Err(ActuarialError::MissingData(_))
        ));

        let det_nan = VulReturnAssumption::Deterministic {
            allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
            returns: HashMap::from([(AssetClass::Equity, f64::NAN)]),
        };
        assert!(matches!(
            det_nan.weighted_monthly_return(1),
            Err(ActuarialError::Validation(_))
        ));

        let scen_short = VulReturnAssumption::Scenario {
            allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
            return_series: HashMap::from([(AssetClass::Equity, vec![0.01, 0.02])]),
        };
        assert!((scen_short.weighted_monthly_return(2).unwrap() - 0.02).abs() < 1e-15);
        assert!(matches!(
            scen_short.weighted_monthly_return(3),
            Err(ActuarialError::MissingData(_))
        ));

        let mut arr: [Option<Vec<f64>>; AssetClass::COUNT] = Default::default();
        arr[AssetClass::Equity.index()] = Some(vec![0.01]);
        let mut alloc_array = [0.0; AssetClass::COUNT];
        alloc_array[AssetClass::Equity.index()] = 0.6;
        alloc_array[AssetClass::FixedIncome.index()] = 0.4;
        let shared_missing = VulReturnAssumption::SharedScenario {
            allocations: HashMap::from([(AssetClass::Equity, 0.6), (AssetClass::FixedIncome, 0.4)]),
            alloc_array,
            series: Arc::new(ScenarioReturnSeries::from_array(arr)),
            month_offset: 0,
        };
        assert!(matches!(
            shared_missing.weighted_monthly_return(1),
            Err(ActuarialError::MissingData(_))
        ));

        let blended = VulReturnAssumption::Blended {
            allocations: Arc::new(HashMap::from([(AssetClass::Equity, 1.0)])),
            monthly: vec![0.01],
        };
        assert!(matches!(
            blended.weighted_monthly_return(2),
            Err(ActuarialError::MissingData(_))
        ));

        // Seasoned SharedScenario with month_offset = 11 maps policy_month 12 -> series[0].
        let mut seasoned_arr: [Option<Vec<f64>>; AssetClass::COUNT] = Default::default();
        seasoned_arr[AssetClass::Equity.index()] = Some(vec![0.025, -0.01]);
        let mut seasoned_alloc = [0.0; AssetClass::COUNT];
        seasoned_alloc[AssetClass::Equity.index()] = 1.0;
        let seasoned = VulReturnAssumption::SharedScenario {
            allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
            alloc_array: seasoned_alloc,
            series: Arc::new(ScenarioReturnSeries::from_array(seasoned_arr)),
            month_offset: 11,
        };
        assert!(matches!(
            seasoned.weighted_monthly_return(11),
            Err(ActuarialError::MissingData(_))
        ));
        assert!((seasoned.weighted_monthly_return(12).unwrap() - 0.025).abs() < 1e-15);
        assert!((seasoned.weighted_monthly_return(13).unwrap() - (-0.01)).abs() < 1e-15);
        assert!(matches!(
            seasoned.weighted_monthly_return(14),
            Err(ActuarialError::MissingData(_))
        ));
    }

    #[test]
    fn weighted_monthly_return_sums_deterministically_in_asset_class_order() {
        let mut alloc = HashMap::new();
        let mut rets = HashMap::new();
        for (i, class) in AssetClass::ALL.iter().enumerate() {
            alloc.insert(*class, 1.0 / AssetClass::COUNT as f64);
            rets.insert(*class, 0.01 * (i as f64 + 1.0));
        }
        let det = VulReturnAssumption::Deterministic {
            allocations: alloc.clone(),
            returns: rets.clone(),
        };
        let expected: f64 = AssetClass::ALL
            .iter()
            .map(|c| {
                let annual = rets[c];
                alloc[c] * ((1.0 + annual).powf(1.0 / 12.0) - 1.0)
            })
            .sum();
        assert_eq!(
            det.weighted_monthly_return(1).unwrap().to_bits(),
            expected.to_bits()
        );
    }
}
