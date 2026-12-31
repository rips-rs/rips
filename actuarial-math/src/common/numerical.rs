//! Pure numerical comparison policy, exact/deterministic/independent-draw
//! comparators, and cohort/portfolio systematic-bias controls
//! (`spec/numerical-policy/`, `#642` NUM-01..03).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability, ResearchExceptionConfig,
};
use super::manifest::sha256_hex;

/// Independent version of the compiled default [`NumericalPolicy`] (`NUM-01`,
/// `REQ-101`). Intentionally decoupled from `CURRENT_CONTROL_CATALOG_VERSION`.
pub const CURRENT_NUMERICAL_POLICY_VERSION: &str = "2026.12.1";

/// Synthetic cohort identifier used for the unnetted overall portfolio rollup
/// (`NUM-03`, `REQ-302`).
pub const PORTFOLIO_COHORT_ID: &str = "__portfolio__";

/// Default cohort identifier assigned when a record is not mapped to an
/// explicit cohort in [`compare_deterministic_series`].
pub const DEFAULT_COHORT_ID: &str = "__default__";

/// Classification of a metric's comparison semantics (`NUM-01`, `REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    ExactIdentity,
    ExactDiscreteCount,
    ExactDate,
    ExactBookedMinorUnit,
    BitIdenticalF64,
    ContinuousF64,
}

/// Physical or accounting unit of a metric (`NUM-01`, `REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricUnit {
    Dimensionless,
    CurrencyMinorUnits,
    CurrencyMajorUnits,
    Count,
    Date,
    Rate,
    Years,
    Identifier,
    BasisPoints,
}

/// Numerical representation / precision regime (`NUM-01`, `REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrecisionClass {
    ExactInteger,
    ExactStringOrDate,
    Float64,
    Float32Gpu,
    MixedPrecision,
}

/// Execution / computational kernel context (`NUM-01`, `REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelClass {
    ExactMetadata,
    CpuF64,
    GpuF32,
    GpuMixed,
    CrossPath,
    StochasticIndependent,
}

/// Scope at which the primary comparison rule applies (`NUM-01`, `REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToleranceScale {
    PerRecord,
    PerCohort,
    PerBlock,
    PerScenario,
    Portfolio,
}

/// Deterministic combined absolute + named-reference relative tolerance rule
/// (`NUM-02`, `REQ-202`).
///
/// Effective tolerance is `abs_tol` when `zero_band` is `Some(zb)` and
/// `|reference| <= zb`, otherwise `abs_tol + rel_tol * |reference|`.
/// Passing boundary is inclusive (`|actual - reference| <= effective_tol`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeterministicRule {
    pub abs_tol: f64,
    pub rel_tol: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_band: Option<f64>,
}

impl DeterministicRule {
    pub fn validate(&self, metric_id: &str) -> Result<(), String> {
        if !self.abs_tol.is_finite() || self.abs_tol < 0.0 {
            return Err(format!(
                "metric '{metric_id}' deterministic.abs_tol must be finite and >= 0.0, got {}",
                self.abs_tol
            ));
        }
        if !self.rel_tol.is_finite() || self.rel_tol < 0.0 {
            return Err(format!(
                "metric '{metric_id}' deterministic.rel_tol must be finite and >= 0.0, got {}",
                self.rel_tol
            ));
        }
        if let Some(zb) = self.zero_band
            && (!zb.is_finite() || zb < 0.0)
        {
            return Err(format!(
                "metric '{metric_id}' deterministic.zero_band must be finite and >= 0.0, got {zb}"
            ));
        }
        Ok(())
    }

    #[inline]
    pub fn effective_tolerance(&self, reference: f64) -> f64 {
        let abs_ref = reference.abs();
        match self.zero_band {
            Some(zb) if abs_ref <= zb => self.abs_tol,
            _ => self.abs_tol + self.rel_tol * abs_ref,
        }
    }
}

/// Uncertainty estimation method for independent-draw equivalence tests
/// (`NUM-02`, `REQ-203`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncertaintyMethod {
    WelchTost,
    PairedTost,
    NormalApproximationTost,
}

/// Pre-specified equivalence margin and sample-size rule for independent Monte
/// Carlo draws (`NUM-02`, `REQ-203`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndependentDrawRule {
    pub uncertainty_method: UncertaintyMethod,
    pub equivalence_margin_abs: f64,
    pub equivalence_margin_rel: f64,
    pub confidence_level: f64,
    pub min_sample_size: usize,
}

impl IndependentDrawRule {
    pub fn validate(&self, metric_id: &str) -> Result<(), String> {
        if !self.equivalence_margin_abs.is_finite() || self.equivalence_margin_abs < 0.0 {
            return Err(format!(
                "metric '{metric_id}' independent_draw.equivalence_margin_abs must be finite and >= 0.0, got {}",
                self.equivalence_margin_abs
            ));
        }
        if !self.equivalence_margin_rel.is_finite() || self.equivalence_margin_rel < 0.0 {
            return Err(format!(
                "metric '{metric_id}' independent_draw.equivalence_margin_rel must be finite and >= 0.0, got {}",
                self.equivalence_margin_rel
            ));
        }
        if self.equivalence_margin_abs == 0.0 && self.equivalence_margin_rel == 0.0 {
            return Err(format!(
                "metric '{metric_id}' independent_draw must declare equivalence_margin_abs > 0.0 or equivalence_margin_rel > 0.0"
            ));
        }
        if !self.confidence_level.is_finite()
            || self.confidence_level <= 0.5
            || self.confidence_level >= 1.0
        {
            return Err(format!(
                "metric '{metric_id}' independent_draw.confidence_level must be in (0.5, 1.0), got {}",
                self.confidence_level
            ));
        }
        if self.min_sample_size < 2 {
            return Err(format!(
                "metric '{metric_id}' independent_draw.min_sample_size must be >= 2, got {}",
                self.min_sample_size
            ));
        }
        Ok(())
    }
}

/// Independent aggregate business materiality and directional-bias limits
/// (`NUM-03`, `REQ-301`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialityRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_signed_aggregate_diff: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_signed_aggregate_rel: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mean_signed_bias: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_directional_fraction: Option<f64>,
}

impl MaterialityRule {
    pub fn validate(&self, metric_id: &str) -> Result<(), String> {
        for (field, val) in [
            ("max_signed_aggregate_diff", self.max_signed_aggregate_diff),
            ("max_signed_aggregate_rel", self.max_signed_aggregate_rel),
            ("max_mean_signed_bias", self.max_mean_signed_bias),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || v < 0.0)
            {
                return Err(format!(
                    "metric '{metric_id}' materiality.{field} must be finite and >= 0.0, got {v}"
                ));
            }
        }
        if let Some(frac) = self.max_directional_fraction
            && (!frac.is_finite() || !(0.5..=1.0).contains(&frac))
        {
            return Err(format!(
                "metric '{metric_id}' materiality.max_directional_fraction must be in [0.5, 1.0], got {frac}"
            ));
        }
        Ok(())
    }
}

/// Complete comparison policy for one named metric (`NUM-01`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricComparisonPolicy {
    pub metric_id: String,
    pub kind: MetricKind,
    pub units: MetricUnit,
    pub precision: PrecisionClass,
    pub kernel: KernelClass,
    pub scale: ToleranceScale,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deterministic: Option<DeterministicRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_draw: Option<IndependentDrawRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materiality: Option<MaterialityRule>,
    #[serde(default)]
    pub bit_identity_locked: bool,
}

impl MetricComparisonPolicy {
    pub fn validate(&self) -> Result<(), String> {
        let id = self.metric_id.trim();
        if id.is_empty() {
            return Err("metric_id must be non-empty".to_string());
        }
        match self.kind {
            MetricKind::BitIdenticalF64 => {
                if !self.bit_identity_locked {
                    return Err(format!(
                        "metric '{id}' with kind bit_identical_f64 must have bit_identity_locked = true"
                    ));
                }
                if self.deterministic.is_some() || self.independent_draw.is_some() {
                    return Err(format!(
                        "metric '{id}' with kind bit_identical_f64 cannot attach numeric tolerance rules"
                    ));
                }
            }
            MetricKind::ExactIdentity
            | MetricKind::ExactDiscreteCount
            | MetricKind::ExactDate
            | MetricKind::ExactBookedMinorUnit => {
                if self.deterministic.is_some() || self.independent_draw.is_some() {
                    return Err(format!(
                        "exact metric '{id}' cannot attach floating-point tolerance rules"
                    ));
                }
            }
            MetricKind::ContinuousF64 => {
                if let Some(ref d) = self.deterministic {
                    d.validate(id)?;
                }
                if let Some(ref i) = self.independent_draw {
                    i.validate(id)?;
                }
            }
        }
        if let Some(ref m) = self.materiality {
            m.validate(id)?;
        }
        Ok(())
    }
}

/// Optional TOML override file schema (`RunConfig.numerical_policy_file`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumericalPolicyOverrideFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_version: Option<String>,
    pub metrics: BTreeMap<String, MetricOverrideSpec>,
}

/// Per-metric rule overrides in [`NumericalPolicyOverrideFile`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricOverrideSpec {
    #[serde(default)]
    pub deterministic: Option<DeterministicRule>,
    #[serde(default)]
    pub independent_draw: Option<IndependentDrawRule>,
    #[serde(default)]
    pub materiality: Option<MaterialityRule>,
}

/// Frozen, content-hashed numerical comparison policy (`NUM-01`, `REQ-101..104`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NumericalPolicy {
    pub policy_version: String,
    pub base_policy_version: String,
    pub policy_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_file_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relaxed_metrics: Vec<String>,
    #[serde(default)]
    pub metrics: BTreeMap<String, MetricComparisonPolicy>,
}

impl NumericalPolicy {
    /// Compiled default numerical policy (`CURRENT_NUMERICAL_POLICY_VERSION`).
    pub fn default_policy() -> Self {
        let mut metrics = BTreeMap::new();
        let exact = |id: &str,
                     kind: MetricKind,
                     units: MetricUnit,
                     precision: PrecisionClass,
                     scale: ToleranceScale| {
            MetricComparisonPolicy {
                metric_id: id.to_string(),
                kind,
                units,
                precision,
                kernel: KernelClass::ExactMetadata,
                scale,
                deterministic: None,
                independent_draw: None,
                materiality: None,
                bit_identity_locked: false,
            }
        };
        let continuous = |id: &str,
                          units: MetricUnit,
                          precision: PrecisionClass,
                          kernel: KernelClass,
                          scale: ToleranceScale,
                          deterministic: Option<DeterministicRule>,
                          independent_draw: Option<IndependentDrawRule>,
                          materiality: Option<MaterialityRule>| {
            MetricComparisonPolicy {
                metric_id: id.to_string(),
                kind: MetricKind::ContinuousF64,
                units,
                precision,
                kernel,
                scale,
                deterministic,
                independent_draw,
                materiality,
                bit_identity_locked: false,
            }
        };

        for m in [
            exact(
                "policy_id",
                MetricKind::ExactIdentity,
                MetricUnit::Identifier,
                PrecisionClass::ExactStringOrDate,
                ToleranceScale::PerRecord,
            ),
            exact(
                "scenario_id",
                MetricKind::ExactIdentity,
                MetricUnit::Identifier,
                PrecisionClass::ExactStringOrDate,
                ToleranceScale::PerScenario,
            ),
            exact(
                "policy_count",
                MetricKind::ExactDiscreteCount,
                MetricUnit::Count,
                PrecisionClass::ExactInteger,
                ToleranceScale::Portfolio,
            ),
            exact(
                "scenario_count",
                MetricKind::ExactDiscreteCount,
                MetricUnit::Count,
                PrecisionClass::ExactInteger,
                ToleranceScale::Portfolio,
            ),
            exact(
                "valuation_date",
                MetricKind::ExactDate,
                MetricUnit::Date,
                PrecisionClass::ExactStringOrDate,
                ToleranceScale::PerRecord,
            ),
            exact(
                "booked_minor_units",
                MetricKind::ExactBookedMinorUnit,
                MetricUnit::CurrencyMinorUnits,
                PrecisionClass::ExactInteger,
                ToleranceScale::PerRecord,
            ),
            MetricComparisonPolicy {
                metric_id: "golden_bit_identity".to_string(),
                kind: MetricKind::BitIdenticalF64,
                units: MetricUnit::CurrencyMajorUnits,
                precision: PrecisionClass::Float64,
                kernel: KernelClass::CpuF64,
                scale: ToleranceScale::PerRecord,
                deterministic: None,
                independent_draw: None,
                materiality: None,
                bit_identity_locked: true,
            },
            continuous(
                "inforce_exposure",
                MetricUnit::Dimensionless,
                PrecisionClass::Float64,
                KernelClass::CpuF64,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-12,
                    rel_tol: 1e-12,
                    zero_band: Some(1e-12),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: Some(1e-9),
                    max_signed_aggregate_rel: Some(1e-11),
                    max_mean_signed_bias: Some(1e-12),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "account_value",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float64,
                KernelClass::CpuF64,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-6,
                    rel_tol: 1e-9,
                    zero_band: Some(1.0),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: Some(1e-3),
                    max_signed_aggregate_rel: Some(1e-8),
                    max_mean_signed_bias: Some(1e-6),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "cash_flow",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float64,
                KernelClass::CpuF64,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-6,
                    rel_tol: 1e-9,
                    zero_band: Some(1.0),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: Some(1e-3),
                    max_signed_aggregate_rel: Some(1e-8),
                    max_mean_signed_bias: Some(1e-6),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "statutory_reserve",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float64,
                KernelClass::CpuF64,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-6,
                    rel_tol: 1e-9,
                    zero_band: Some(1.0),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: Some(1e-2),
                    max_signed_aggregate_rel: Some(1e-8),
                    max_mean_signed_bias: Some(1e-5),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "gaap_reserve",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float64,
                KernelClass::CpuF64,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-6,
                    rel_tol: 1e-9,
                    zero_band: Some(1.0),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: Some(1e-2),
                    max_signed_aggregate_rel: Some(1e-8),
                    max_mean_signed_bias: Some(1e-5),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "tax_reserve",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float64,
                KernelClass::CpuF64,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-6,
                    rel_tol: 1e-9,
                    zero_band: Some(1.0),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: Some(1e-2),
                    max_signed_aggregate_rel: Some(1e-8),
                    max_mean_signed_bias: Some(1e-5),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "gpu_f32_reserve",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float32Gpu,
                KernelClass::GpuF32,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-2,
                    rel_tol: 5e-4,
                    zero_band: Some(1.0),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: None,
                    max_signed_aggregate_rel: Some(5e-4),
                    max_mean_signed_bias: None,
                    max_directional_fraction: Some(0.85),
                }),
            ),
            continuous(
                "bond_market_value",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float64,
                KernelClass::CpuF64,
                ToleranceScale::PerRecord,
                Some(DeterministicRule {
                    abs_tol: 1e-6,
                    rel_tol: 1e-9,
                    zero_band: Some(1.0),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: Some(1e-2),
                    max_signed_aggregate_rel: Some(1e-8),
                    max_mean_signed_bias: Some(1e-5),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "effective_duration",
                MetricUnit::Years,
                PrecisionClass::MixedPrecision,
                KernelClass::CrossPath,
                ToleranceScale::PerBlock,
                Some(DeterministicRule {
                    abs_tol: 1e-4,
                    rel_tol: 1e-5,
                    zero_band: Some(1e-2),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: None,
                    max_signed_aggregate_rel: Some(1e-4),
                    max_mean_signed_bias: Some(1e-4),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "pathwise_greek",
                MetricUnit::Dimensionless,
                PrecisionClass::MixedPrecision,
                KernelClass::CrossPath,
                ToleranceScale::PerBlock,
                Some(DeterministicRule {
                    abs_tol: 1e-4,
                    rel_tol: 1e-5,
                    zero_band: Some(1e-2),
                }),
                None,
                Some(MaterialityRule {
                    max_signed_aggregate_diff: None,
                    max_signed_aggregate_rel: Some(1e-4),
                    max_mean_signed_bias: Some(1e-4),
                    max_directional_fraction: None,
                }),
            ),
            continuous(
                "stochastic_cte",
                MetricUnit::CurrencyMajorUnits,
                PrecisionClass::Float64,
                KernelClass::StochasticIndependent,
                ToleranceScale::PerBlock,
                Some(DeterministicRule {
                    abs_tol: 1e-4,
                    rel_tol: 1e-6,
                    zero_band: Some(1.0),
                }),
                Some(IndependentDrawRule {
                    uncertainty_method: UncertaintyMethod::WelchTost,
                    equivalence_margin_abs: 1e-2,
                    equivalence_margin_rel: 5e-3,
                    confidence_level: 0.95,
                    min_sample_size: 30,
                }),
                Some(MaterialityRule {
                    max_signed_aggregate_diff: None,
                    max_signed_aggregate_rel: Some(5e-3),
                    max_mean_signed_bias: None,
                    max_directional_fraction: None,
                }),
            ),
        ] {
            metrics.insert(m.metric_id.clone(), m);
        }

        Self::try_new(CURRENT_NUMERICAL_POLICY_VERSION, metrics)
            .expect("built-in NumericalPolicy::default_policy() must be valid")
    }

    /// Construct a validated custom [`NumericalPolicy`] (e.g. for synthetic test
    /// fixtures) and compute its canonical SHA-256 `policy_hash`.
    pub fn try_new(
        policy_version: impl Into<String>,
        metrics: BTreeMap<String, MetricComparisonPolicy>,
    ) -> Result<Self, String> {
        let policy_version = policy_version.into();
        if policy_version.trim().is_empty() {
            return Err("policy_version must be non-empty".to_string());
        }
        for (key, policy) in &metrics {
            if key != &policy.metric_id {
                return Err(format!(
                    "metrics map key '{key}' does not match policy.metric_id '{}'",
                    policy.metric_id
                ));
            }
            policy.validate()?;
        }
        let mut out = Self {
            policy_version: policy_version.clone(),
            base_policy_version: policy_version,
            policy_hash: String::new(),
            override_file_hash: None,
            relaxed_metrics: Vec::new(),
            metrics,
        };
        out.policy_hash = out.compute_hash()?;
        Ok(out)
    }

    /// Recompute the canonical SHA-256 hash over policy content.
    pub fn compute_hash(&self) -> Result<String, String> {
        #[derive(Serialize)]
        struct HashPayload<'a> {
            policy_version: &'a str,
            base_policy_version: &'a str,
            override_file_hash: Option<&'a str>,
            relaxed_metrics: &'a [String],
            metrics: &'a BTreeMap<String, MetricComparisonPolicy>,
        }
        let canonical = serde_json::to_vec(&HashPayload {
            policy_version: &self.policy_version,
            base_policy_version: &self.base_policy_version,
            override_file_hash: self.override_file_hash.as_deref(),
            relaxed_metrics: &self.relaxed_metrics,
            metrics: &self.metrics,
        })
        .map_err(|e| format!("serialize numerical policy for hashing: {e}"))?;
        Ok(sha256_hex(&canonical))
    }

    /// Validate all rules and confirm `self.policy_hash` matches canonical content.
    pub fn verify_hash(&self) -> Result<(), String> {
        if self.policy_version.trim().is_empty() || self.base_policy_version.trim().is_empty() {
            return Err("numerical policy version fields must be non-empty".to_string());
        }
        for (key, policy) in &self.metrics {
            if key != &policy.metric_id {
                return Err(format!(
                    "metrics map key '{key}' does not match policy.metric_id '{}'",
                    policy.metric_id
                ));
            }
            policy.validate()?;
        }
        let expected = self.compute_hash()?;
        if self.policy_hash != expected {
            return Err(format!(
                "numerical policy hash mismatch: manifest recorded '{}', recomputed '{expected}'",
                self.policy_hash
            ));
        }
        Ok(())
    }

    /// Reconstruct an immutable historical policy from a persisted `RunManifest`
    /// snapshot, rejecting tampered hashes or invalid rules (`#642`, `#646`).
    pub fn from_manifest_snapshot(snapshot: &NumericalPolicy) -> Result<Self, String> {
        snapshot.verify_hash()?;
        Ok(snapshot.clone())
    }

    /// Look up a metric policy by `metric_id`, rejecting unknown metrics loudly.
    pub fn metric(&self, metric_id: &str) -> Result<&MetricComparisonPolicy, String> {
        self.metrics.get(metric_id).ok_or_else(|| {
            format!(
                "unknown numerical metric '{metric_id}' in policy '{}'",
                self.policy_version
            )
        })
    }

    /// Apply a TOML override string onto this base policy (`NUM-01`, `REQ-103`,
    /// `REQ-104`).
    ///
    /// - Rejects unknown TOML fields and unknown `metric_id`s.
    /// - Rejects any override targeting `Exact*` or `BitIdenticalF64`
    ///   (`bit_identity_locked = true`) metrics.
    /// - Permits tightened continuous overrides on production runs.
    /// - Rejects relaxed continuous tolerances or materiality limits unless a
    ///   valid `research_exception` sets `allow_relaxed_numerical_policy = true`.
    pub fn apply_toml_override(
        &self,
        toml_str: &str,
        research_exception: Option<&ResearchExceptionConfig>,
    ) -> Result<Self, String> {
        let override_file: NumericalPolicyOverrideFile = toml::from_str(toml_str)
            .map_err(|e| format!("parse numerical policy TOML override: {e}"))?;
        if override_file.metrics.is_empty() {
            return Err(
                "numerical policy override must declare at least one [metrics.<metric_id>] section"
                    .to_string(),
            );
        }

        let mut next_metrics = self.metrics.clone();
        let mut relaxed = BTreeSet::new();

        for (metric_id, spec) in override_file.metrics {
            let base_metric = self.metrics.get(&metric_id).ok_or_else(|| {
                format!(
                    "unknown numerical metric '{metric_id}' in numerical_policy_file (not in base policy '{}')",
                    self.policy_version
                )
            })?;
            if base_metric.bit_identity_locked || base_metric.kind != MetricKind::ContinuousF64 {
                return Err(format!(
                    "cannot override or relax exact/bit-identical metric '{metric_id}' (kind={:?}, bit_identity_locked={})",
                    base_metric.kind, base_metric.bit_identity_locked
                ));
            }
            if spec.deterministic.is_none()
                && spec.independent_draw.is_none()
                && spec.materiality.is_none()
            {
                return Err(format!(
                    "override for metric '{metric_id}' must specify at least one of deterministic, independent_draw, or materiality"
                ));
            }

            let mut updated = base_metric.clone();
            if let Some(ref d) = spec.deterministic {
                let mut merged_d = d.clone();
                if merged_d.zero_band.is_none() {
                    merged_d.zero_band =
                        base_metric.deterministic.as_ref().and_then(|b| b.zero_band);
                }
                merged_d.validate(&metric_id)?;
                updated.deterministic = Some(merged_d);
            }
            if let Some(ref i) = spec.independent_draw {
                i.validate(&metric_id)?;
                updated.independent_draw = Some(i.clone());
            }
            if let Some(ref m) = spec.materiality {
                let merged_m = match &base_metric.materiality {
                    Some(base_m) => MaterialityRule {
                        max_signed_aggregate_diff: m
                            .max_signed_aggregate_diff
                            .or(base_m.max_signed_aggregate_diff),
                        max_signed_aggregate_rel: m
                            .max_signed_aggregate_rel
                            .or(base_m.max_signed_aggregate_rel),
                        max_mean_signed_bias: m
                            .max_mean_signed_bias
                            .or(base_m.max_mean_signed_bias),
                        max_directional_fraction: m
                            .max_directional_fraction
                            .or(base_m.max_directional_fraction),
                    },
                    None => m.clone(),
                };
                merged_m.validate(&metric_id)?;
                updated.materiality = Some(merged_m);
            }
            updated.validate()?;

            if metric_override_relaxes(base_metric, &updated) {
                relaxed.insert(metric_id.clone());
            }
            next_metrics.insert(metric_id, updated);
        }

        let relaxed_metrics: Vec<String> = relaxed.into_iter().collect();
        if !relaxed_metrics.is_empty() {
            match research_exception {
                Some(exc) => {
                    exc.validate().map_err(|e| {
                        format!("numerical policy relaxation for {relaxed_metrics:?} rejected: {e}")
                    })?;
                    if !exc.allow_relaxed_numerical_policy {
                        return Err(format!(
                            "numerical policy relaxation for metric(s) {relaxed_metrics:?} requires research_exception.allow_relaxed_numerical_policy = true"
                        ));
                    }
                }
                None => {
                    return Err(format!(
                        "numerical policy relaxation for metric(s) {relaxed_metrics:?} is prohibited on production runs without a governed research_exception"
                    ));
                }
            }
        }

        let policy_version = match override_file.policy_version {
            Some(v) => {
                if v.trim().is_empty() {
                    return Err("override policy_version must be non-empty when set".to_string());
                }
                v
            }
            None => format!("{}+override", self.policy_version),
        };

        let mut out = Self {
            policy_version,
            base_policy_version: self.base_policy_version.clone(),
            policy_hash: String::new(),
            override_file_hash: Some(sha256_hex(toml_str.as_bytes())),
            relaxed_metrics,
            metrics: next_metrics,
        };
        out.policy_hash = out.compute_hash()?;
        Ok(out)
    }
}

fn opt_limit_relaxed(old: Option<f64>, new: Option<f64>) -> bool {
    match (old, new) {
        (Some(_), None) => true,
        (Some(o), Some(n)) => n > o,
        (None, _) => false,
    }
}

fn zero_band_relaxed(old: Option<f64>, new: Option<f64>) -> bool {
    match (old, new) {
        // Removing a zero_band or shrinking it allows rel_tol*abs(ref) on small values.
        (Some(_), None) => true,
        (Some(o), Some(n)) => n < o,
        (None, _) => false,
    }
}

fn metric_override_relaxes(
    base: &MetricComparisonPolicy,
    updated: &MetricComparisonPolicy,
) -> bool {
    if let (Some(old_d), Some(new_d)) = (&base.deterministic, &updated.deterministic)
        && (new_d.abs_tol > old_d.abs_tol
            || new_d.rel_tol > old_d.rel_tol
            || zero_band_relaxed(old_d.zero_band, new_d.zero_band))
    {
        return true;
    }
    if let (Some(old_i), Some(new_i)) = (&base.independent_draw, &updated.independent_draw)
        && (new_i.equivalence_margin_abs > old_i.equivalence_margin_abs
            || new_i.equivalence_margin_rel > old_i.equivalence_margin_rel
            || new_i.confidence_level < old_i.confidence_level
            || new_i.min_sample_size < old_i.min_sample_size)
    {
        return true;
    }
    if let (Some(old_m), Some(new_m)) = (&base.materiality, &updated.materiality)
        && (opt_limit_relaxed(
            old_m.max_signed_aggregate_diff,
            new_m.max_signed_aggregate_diff,
        ) || opt_limit_relaxed(
            old_m.max_signed_aggregate_rel,
            new_m.max_signed_aggregate_rel,
        ) || opt_limit_relaxed(old_m.max_mean_signed_bias, new_m.max_mean_signed_bias)
            || opt_limit_relaxed(
                old_m.max_directional_fraction,
                new_m.max_directional_fraction,
            ))
    {
        return true;
    }
    false
}

// ============================================================================
// Exact & Bit-Identity Comparators (NUM-01)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExactComparisonOutcome {
    Passed,
    Failed {
        expected: String,
        actual: String,
        reason: String,
    },
}

impl ExactComparisonOutcome {
    #[inline]
    pub const fn is_passed(&self) -> bool {
        matches!(self, Self::Passed)
    }
}

pub fn compare_exact_id(expected: &str, actual: &str) -> ExactComparisonOutcome {
    if expected == actual {
        ExactComparisonOutcome::Passed
    } else {
        ExactComparisonOutcome::Failed {
            expected: expected.to_string(),
            actual: actual.to_string(),
            reason: "exact_id_mismatch".to_string(),
        }
    }
}

pub fn compare_exact_count(expected: u64, actual: u64) -> ExactComparisonOutcome {
    if expected == actual {
        ExactComparisonOutcome::Passed
    } else {
        ExactComparisonOutcome::Failed {
            expected: expected.to_string(),
            actual: actual.to_string(),
            reason: "exact_discrete_count_mismatch".to_string(),
        }
    }
}

/// Guard forbidding integer discrete-count equality on fractional exposures
/// (`NUM-01`, `REQ-102`).
pub fn ensure_integer_count(metric_id: &str, value: f64) -> Result<u64, String> {
    if !value.is_finite() {
        return Err(format!(
            "discrete count metric '{metric_id}' encountered non-finite value {value}"
        ));
    }
    if value < 0.0 || value.fract() != 0.0 || value > u64::MAX as f64 {
        return Err(format!(
            "discrete count metric '{metric_id}' requires non-negative integer count (fractional exposure prohibited), got {value}"
        ));
    }
    Ok(value as u64)
}

pub fn compare_exact_date(expected: NaiveDate, actual: NaiveDate) -> ExactComparisonOutcome {
    if expected == actual {
        ExactComparisonOutcome::Passed
    } else {
        ExactComparisonOutcome::Failed {
            expected: expected.to_string(),
            actual: actual.to_string(),
            reason: "exact_date_mismatch".to_string(),
        }
    }
}

pub fn compare_exact_minor_units(expected: i128, actual: i128) -> ExactComparisonOutcome {
    if expected == actual {
        ExactComparisonOutcome::Passed
    } else {
        ExactComparisonOutcome::Failed {
            expected: expected.to_string(),
            actual: actual.to_string(),
            reason: "exact_booked_minor_units_mismatch".to_string(),
        }
    }
}

pub fn compare_bit_identical_f64(expected: f64, actual: f64) -> ExactComparisonOutcome {
    if !expected.is_finite() || !actual.is_finite() {
        return ExactComparisonOutcome::Failed {
            expected: format!("{expected}"),
            actual: format!("{actual}"),
            reason: "non_finite_value_prohibited".to_string(),
        };
    }
    if expected.to_bits() == actual.to_bits() {
        ExactComparisonOutcome::Passed
    } else {
        ExactComparisonOutcome::Failed {
            expected: format!("{expected} (0x{:016x})", expected.to_bits()),
            actual: format!("{actual} (0x{:016x})", actual.to_bits()),
            reason: "bit_identity_0_ulp_mismatch".to_string(),
        }
    }
}

// ============================================================================
// Deterministic Value & ID-Keyed Series Comparators (NUM-02, NUM-03)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeterministicPointOutcome {
    Passed {
        signed_diff: f64,
        abs_diff: f64,
        effective_tol: f64,
    },
    FailedTolerance {
        signed_diff: f64,
        abs_diff: f64,
        effective_tol: f64,
    },
    FailedNonFinite {
        reason: String,
    },
}

impl DeterministicPointOutcome {
    #[inline]
    pub const fn is_passed(&self) -> bool {
        matches!(self, Self::Passed { .. })
    }
}

pub fn compare_deterministic_value(
    rule: &DeterministicRule,
    reference: f64,
    actual: f64,
) -> DeterministicPointOutcome {
    if !reference.is_finite() || !actual.is_finite() {
        return DeterministicPointOutcome::FailedNonFinite {
            reason: format!("non-finite comparison value: reference={reference}, actual={actual}"),
        };
    }
    let signed_diff = actual - reference;
    let abs_diff = signed_diff.abs();
    let effective_tol = rule.effective_tolerance(reference);
    if abs_diff <= effective_tol {
        DeterministicPointOutcome::Passed {
            signed_diff,
            abs_diff,
            effective_tol,
        }
    } else {
        DeterministicPointOutcome::FailedTolerance {
            signed_diff,
            abs_diff,
            effective_tol,
        }
    }
}

/// Worst-scenario (non-pooled) statistics retained alongside a pooled
/// multi-scenario [`CohortBiasSummary`] so familiar statistical names are never
/// conflated with cross-scenario maxima or sums (`#852`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorstScenarioBiasSummary {
    pub max_abs_error: f64,
    pub max_abs_aggregate_diff: f64,
    pub sum_scenario_abs_aggregate_diff: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_abs_error: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_abs_error: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_abs_error: Option<f64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub percentiles_omitted: bool,
}

/// Cohort- or portfolio-level aggregate materiality and directional bias
/// summary (`NUM-03`, `REQ-301`, `REQ-302`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CohortBiasSummary {
    pub cohort_id: String,
    pub sample_size: usize,
    pub max_abs_error: f64,
    pub p50_abs_error: f64,
    pub p95_abs_error: f64,
    pub p99_abs_error: f64,
    pub signed_aggregate_diff: f64,
    pub abs_aggregate_diff: f64,
    pub signed_aggregate_rel: f64,
    pub mean_signed_bias: f64,
    pub positive_count: usize,
    pub negative_count: usize,
    pub zero_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_record_id: Option<String>,
    pub individual_failures: usize,
    pub materiality_breached: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breach_reasons: Vec<String>,
    /// True when computed in inline mode without retaining per-record error
    /// vectors (`p50/p95/p99` are zeroed; `#782a`), or on pooled multi-scenario
    /// merges spanning `>= 2` non-empty scenarios (`#852`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub percentiles_omitted: bool,
    /// Sum of `|reference|` across observations (`Some` for current runs, `None`
    /// for legacy summaries lacking the denominator; `#852`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_abs_sum: Option<f64>,
    /// True when a multi-scenario merge lacked `reference_abs_sum` and had no
    /// fallback denominator, leaving `signed_aggregate_rel` explicitly omitted (`#852`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub signed_aggregate_rel_omitted: bool,
    /// Separate worst-scenario summary populated only on multi-scenario merges (`#852`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_scenario: Option<WorstScenarioBiasSummary>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Reuse a `String` buffer without allocating when the source matches or fits capacity.
///
/// On first write into an empty buffer, reserves at least 64 bytes so common IDs
/// (including variable-length descending IDs up to 64 bytes) incur zero steady-state
/// allocations; IDs longer than 64 bytes fall back to amortized `O(log max_len)` growth
/// (owner-approved on PR #814).
#[inline]
pub(crate) fn copy_str_reuse(dst: &mut String, src: &str) {
    if dst.as_str() != src {
        if dst.capacity() == 0 && !src.is_empty() {
            dst.reserve(src.len().max(64));
        }
        dst.clear();
        dst.push_str(src);
    }
}

/// Visit each item of `slice` in canonical `key` order with zero heap allocation
/// for all slice lengths (zero sorting when `len <= 1` or already sorted, stack-sorted
/// for `len <= 16`, and zero-alloc `(key, index)` min-successor scan above 16).
///
/// Production observations carry small bounded sub-collections (typically 1–4
/// accounts, guarantees, or reinsurance lines), hitting the `<= 1` or `<= 16` path.
/// The `O(n²)` scan above 16 avoids per-policy heap allocation on large unsorted
/// synthetic inputs without imposing a hard cap.
#[inline]
pub(crate) fn try_for_each_canonical<'a, T, K: Ord, E>(
    slice: &'a [T],
    key: impl Fn(&'a T) -> K,
    mut f: impl FnMut(&'a T) -> Result<(), E>,
) -> Result<(), E> {
    if slice.len() <= 1 || slice.windows(2).all(|w| key(&w[0]) <= key(&w[1])) {
        for item in slice {
            f(item)?;
        }
        return Ok(());
    }
    if slice.len() <= 16 {
        let mut idx = [0usize; 16];
        let used = &mut idx[..slice.len()];
        for (i, slot) in used.iter_mut().enumerate() {
            *slot = i;
        }
        used.sort_by(|&a, &b| key(&slice[a]).cmp(&key(&slice[b])));
        for &i in used.iter() {
            f(&slice[i])?;
        }
        return Ok(());
    }
    let mut prev: Option<(K, usize)> = None;
    for _ in 0..slice.len() {
        let mut best: Option<(K, usize)> = None;
        for (i, item) in slice.iter().enumerate() {
            let k = key(item);
            if let Some((ref pk, pi)) = prev
                && (&k, i) <= (pk, pi)
            {
                continue;
            }
            if best.as_ref().is_none_or(|(bk, bi)| (&k, i) < (bk, *bi)) {
                best = Some((k, i));
            }
        }
        let Some((bk, bi)) = best else {
            break;
        };
        f(&slice[bi])?;
        prev = Some((bk, bi));
    }
    Ok(())
}

/// Zero-alloc, order-independent IEEE-754 `f64` superaccumulator (`#809`).
///
/// Signed radix-`2^48` limbs cover every finite `f64` bit position (`2^-1074..=2^1023`),
/// making `add` and `merge` strictly commutative and associative with exact final rounding.
/// Tracks active limb bounds (`lo..=hi`) so empty/narrow sums skip inactive limbs on `merge`.
const EXACT_LIMBS: usize = 46;
const EXACT_RADIX_BITS: u32 = 48;
const EXACT_LIMB_MASK_U128: u128 = (1u128 << EXACT_RADIX_BITS) - 1;
const EXACT_LIMB_MASK_I64: i64 = (1i64 << EXACT_RADIX_BITS) - 1;
const EXACT_NORM_THRESHOLD: u16 = 8_192;

#[derive(Debug, Clone)]
pub(crate) struct ExactF64Sum {
    limbs: [i64; EXACT_LIMBS],
    nonfinite: Option<f64>,
    adds: u16,
    lo: u8,
    hi: u8,
}

impl Default for ExactF64Sum {
    fn default() -> Self {
        Self {
            limbs: [0; EXACT_LIMBS],
            nonfinite: None,
            adds: 0,
            lo: EXACT_LIMBS as u8,
            hi: 0,
        }
    }
}

impl ExactF64Sum {
    #[inline]
    fn normalize_carries(&mut self) {
        let mut carry = 0i64;
        for limb in &mut self.limbs[..EXACT_LIMBS - 1] {
            let v = *limb + carry;
            carry = v >> EXACT_RADIX_BITS;
            *limb = v & EXACT_LIMB_MASK_I64;
        }
        self.limbs[EXACT_LIMBS - 1] += carry;
        let mut lo = EXACT_LIMBS;
        let mut hi = 0usize;
        for (i, &v) in self.limbs.iter().enumerate() {
            if v != 0 {
                if lo == EXACT_LIMBS {
                    lo = i;
                }
                hi = i;
            }
        }
        self.lo = lo as u8;
        self.hi = hi as u8;
        // A non-empty normalized accumulator retains limbs up to 2^48 - 1, so preserve 1 unit of
        // headroom to keep `|limbs[i]| <= adds * (2^48 - 1)` invariant across repeated merges.
        self.adds = u16::from(lo < EXACT_LIMBS);
    }

    #[inline]
    pub(crate) fn add(&mut self, x: f64) {
        if !x.is_finite() {
            self.nonfinite = Some(self.nonfinite.map_or(x, |p| p + x));
            return;
        }
        if x == 0.0 {
            return;
        }
        let bits = x.to_bits();
        let neg = (bits >> 63) != 0;
        let exp = ((bits >> 52) & 0x7ff) as usize;
        let frac = bits & ((1u64 << 52) - 1);
        let (sig, shift) = if exp == 0 {
            (frac, 0)
        } else {
            (frac | (1u64 << 52), exp - 1)
        };
        let (idx, off) = (
            shift / EXACT_RADIX_BITS as usize,
            shift % EXACT_RADIX_BITS as usize,
        );
        let sh = (sig as u128) << off;
        let (l0, l1, l2) = (
            (sh & EXACT_LIMB_MASK_U128) as i64,
            ((sh >> EXACT_RADIX_BITS) & EXACT_LIMB_MASK_U128) as i64,
            (sh >> (EXACT_RADIX_BITS * 2)) as i64,
        );
        let (d0, d1, d2) = if neg { (-l0, -l1, -l2) } else { (l0, l1, l2) };
        self.limbs[idx] += d0;
        self.limbs[idx + 1] += d1;
        self.limbs[idx + 2] += d2;
        if (idx as u8) < self.lo {
            self.lo = idx as u8;
        }
        let top = (idx + 2) as u8;
        if top > self.hi {
            self.hi = top;
        }
        self.adds += 1;
        if self.adds >= EXACT_NORM_THRESHOLD {
            self.normalize_carries();
        }
    }

    #[inline]
    pub(crate) fn merge(&mut self, other: &Self) {
        if let Some(nf) = other.nonfinite {
            self.nonfinite = Some(self.nonfinite.map_or(nf, |p| p + nf));
        }
        if other.lo > other.hi {
            return;
        }
        if (self.adds as u32) + (other.adds as u32) >= EXACT_NORM_THRESHOLD as u32 {
            self.normalize_carries();
        }
        let (olo, ohi) = (other.lo as usize, other.hi as usize);
        for i in olo..=ohi {
            self.limbs[i] += other.limbs[i];
        }
        if other.lo < self.lo {
            self.lo = other.lo;
        }
        if other.hi > self.hi {
            self.hi = other.hi;
        }
        self.adds += other.adds;
        if self.adds >= EXACT_NORM_THRESHOLD {
            self.normalize_carries();
        }
    }

    pub(crate) fn to_f64(&self) -> f64 {
        if let Some(nf) = self.nonfinite {
            return nf;
        }
        if self.lo > self.hi {
            return 0.0;
        }
        let mut mag = self.limbs;
        for i in 0..EXACT_LIMBS - 1 {
            let c = mag[i] >> EXACT_RADIX_BITS;
            mag[i] &= EXACT_LIMB_MASK_I64;
            mag[i + 1] += c;
        }
        let neg = mag[EXACT_LIMBS - 1] < 0;
        if neg {
            for v in &mut mag {
                *v = -*v;
            }
            for i in 0..EXACT_LIMBS - 1 {
                let c = mag[i] >> EXACT_RADIX_BITS;
                mag[i] &= EXACT_LIMB_MASK_I64;
                mag[i + 1] += c;
            }
        }
        let Some(hi) = (0..EXACT_LIMBS).rev().find(|&i| mag[i] != 0) else {
            return 0.0;
        };
        let msb = hi * EXACT_RADIX_BITS as usize + (63 - (mag[hi] as u64).leading_zeros() as usize);
        let sign = if neg { 1u64 << 63 } else { 0 };
        if msb <= 51 {
            return f64::from_bits(sign | (mag[0] as u64) | ((mag[1] as u64) << EXACT_RADIX_BITS));
        }
        let rshift = msb - 52;
        let (w, b) = (
            rshift / EXACT_RADIX_BITS as usize,
            rshift % EXACT_RADIX_BITS as usize,
        );
        let gathered = (mag[w] as u128)
            | ((mag.get(w + 1).copied().unwrap_or(0) as u128) << EXACT_RADIX_BITS)
            | ((mag.get(w + 2).copied().unwrap_or(0) as u128) << (EXACT_RADIX_BITS * 2));
        let mut sig = ((gathered >> b) & ((1u128 << 53) - 1)) as u64;
        if rshift > 0 {
            let (rw, rb) = (
                (rshift - 1) / EXACT_RADIX_BITS as usize,
                (rshift - 1) % EXACT_RADIX_BITS as usize,
            );
            let round = ((mag[rw] >> rb) & 1) != 0;
            let low_mask = (1i64 << rb) - 1;
            let sticky = (mag[rw] & low_mask) != 0 || mag[..rw].iter().any(|&x| x != 0);
            if round && (sticky || (sig & 1) != 0) {
                sig += 1;
            }
        }
        let mut exp_bits = (msb - 51) as u64;
        if sig == (1u64 << 53) {
            sig >>= 1;
            exp_bits += 1;
        }
        if exp_bits >= 2047 {
            return if neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        f64::from_bits(sign | (exp_bits << 52) | (sig & ((1u64 << 52) - 1)))
    }
}

// Kept inline (unboxed) so CohortBiasAccumulator::new(false) stays zero-allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
enum BiasSums {
    Float(f64, f64),
    Exact(ExactF64Sum, ExactF64Sum),
}

impl Default for BiasSums {
    fn default() -> Self {
        Self::Exact(ExactF64Sum::default(), ExactF64Sum::default())
    }
}

impl BiasSums {
    #[inline]
    fn add(&mut self, diff: f64, ref_abs: f64) {
        match self {
            Self::Float(s, r) => {
                *s += diff;
                *r += ref_abs;
            }
            Self::Exact(s, r) => {
                s.add(diff);
                r.add(ref_abs);
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        match (self, other) {
            (Self::Float(s, r), Self::Float(os, or)) => {
                *s += *os;
                *r += *or;
            }
            (Self::Exact(s, r), Self::Exact(os, or)) => {
                s.merge(os);
                r.merge(or);
            }
            (dst @ Self::Float(..), Self::Exact(os, or)) => {
                if let Self::Float(s, r) = *dst {
                    let (mut ns, mut nr) = (os.clone(), or.clone());
                    ns.add(s);
                    nr.add(r);
                    *dst = Self::Exact(ns, nr);
                }
            }
            (Self::Exact(s, r), Self::Float(os, or)) => {
                s.add(*os);
                r.add(*or);
            }
        }
    }

    fn finish(&self) -> (f64, f64) {
        match self {
            Self::Float(s, r) => (*s, *r),
            Self::Exact(s, r) => (s.to_f64(), r.to_f64()),
        }
    }
}

/// Bounded `O(1)` accumulator for [`CohortBiasSummary`] (`#782a`).
/// Retains `abs_errors` only when `with_percentiles = true` (`FullAudit`).
#[derive(Debug, Clone, Default)]
pub struct CohortBiasAccumulator {
    sample_size: usize,
    sums: BiasSums,
    max_abs_error: f64,
    worst_record_id: Option<String>,
    positive_count: usize,
    negative_count: usize,
    zero_count: usize,
    individual_failures: usize,
    abs_errors: Option<Vec<f64>>,
}

impl CohortBiasAccumulator {
    /// Create an accumulator; pass `false` in inline mode for exact order-invariant `O(1)` sums.
    pub fn new(with_percentiles: bool) -> Self {
        Self {
            sums: if with_percentiles {
                BiasSums::Float(0.0, 0.0)
            } else {
                BiasSums::default()
            },
            abs_errors: with_percentiles.then(Vec::new),
            ..Self::default()
        }
    }

    /// Record one finite observation, invoking `id_of` only for the new worst record.
    pub fn push(
        &mut self,
        reference: f64,
        actual: f64,
        passed: bool,
        id_of: impl FnOnce() -> String,
    ) {
        self.sample_size += 1;
        if !passed {
            self.individual_failures += 1;
        }
        let diff = actual - reference;
        let abs_err = diff.abs();
        if let Some(errs) = &mut self.abs_errors {
            errs.push(abs_err);
        }
        self.sums.add(diff, reference.abs());
        if abs_err > self.max_abs_error || self.worst_record_id.is_none() {
            self.max_abs_error = abs_err;
            self.worst_record_id = Some(id_of());
        }
        if diff > 0.0 {
            self.positive_count += 1;
        } else if diff < 0.0 {
            self.negative_count += 1;
        } else {
            self.zero_count += 1;
        }
    }

    /// Merge another accumulator in deterministic order, preserving earlier worst on ties.
    pub fn merge(&mut self, other: &Self) {
        self.sample_size += other.sample_size;
        self.sums.merge(&other.sums);
        if other.max_abs_error > self.max_abs_error || self.worst_record_id.is_none() {
            self.max_abs_error = other.max_abs_error;
            if other.worst_record_id.is_some() {
                self.worst_record_id = other.worst_record_id.clone();
            }
        }
        self.positive_count += other.positive_count;
        self.negative_count += other.negative_count;
        self.zero_count += other.zero_count;
        self.individual_failures += other.individual_failures;
        match (&mut self.abs_errors, &other.abs_errors) {
            (Some(dst), Some(src)) => dst.extend_from_slice(src),
            (dst @ Some(_), None) => *dst = None,
            _ => {}
        }
    }

    /// Finalize into a [`CohortBiasSummary`], evaluating materiality once over
    /// the whole-run aggregate.
    pub fn finish(
        self,
        cohort_id: impl Into<String>,
        materiality: Option<&MaterialityRule>,
    ) -> CohortBiasSummary {
        let cohort_id = cohort_id.into();
        let (p50_abs_error, p95_abs_error, p99_abs_error, percentiles_omitted) =
            match self.abs_errors {
                Some(mut abs_errors) => {
                    abs_errors.sort_by(f64::total_cmp);
                    (
                        nearest_rank_percentile(&abs_errors, 50.0),
                        nearest_rank_percentile(&abs_errors, 95.0),
                        nearest_rank_percentile(&abs_errors, 99.0),
                        false,
                    )
                }
                None => (0.0, 0.0, 0.0, true),
            };
        let (signed_sum, ref_abs_sum) = self.sums.finish();
        let abs_aggregate_diff = signed_sum.abs();
        let mean_signed_bias = if self.sample_size > 0 {
            signed_sum / self.sample_size as f64
        } else {
            0.0
        };
        let signed_aggregate_rel = if ref_abs_sum > 0.0 {
            abs_aggregate_diff / ref_abs_sum
        } else if abs_aggregate_diff > 0.0 {
            f64::INFINITY
        } else {
            0.0
        };

        let breach_reasons = evaluate_materiality_rule(
            &cohort_id,
            self.sample_size,
            abs_aggregate_diff,
            signed_aggregate_rel,
            false,
            mean_signed_bias,
            self.positive_count,
            self.negative_count,
            materiality,
        );
        let materiality_breached = !breach_reasons.is_empty();
        CohortBiasSummary {
            cohort_id,
            sample_size: self.sample_size,
            max_abs_error: self.max_abs_error,
            p50_abs_error,
            p95_abs_error,
            p99_abs_error,
            signed_aggregate_diff: signed_sum,
            abs_aggregate_diff,
            signed_aggregate_rel,
            mean_signed_bias,
            positive_count: self.positive_count,
            negative_count: self.negative_count,
            zero_count: self.zero_count,
            worst_record_id: self.worst_record_id,
            individual_failures: self.individual_failures,
            materiality_breached,
            breach_reasons,
            percentiles_omitted,
            reference_abs_sum: Some(ref_abs_sum),
            signed_aggregate_rel_omitted: false,
            worst_scenario: None,
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn evaluate_materiality_rule(
    cohort_id: &str,
    sample_size: usize,
    abs_aggregate_diff: f64,
    signed_aggregate_rel: f64,
    signed_aggregate_rel_omitted: bool,
    mean_signed_bias: f64,
    positive_count: usize,
    negative_count: usize,
    materiality: Option<&MaterialityRule>,
) -> Vec<String> {
    let mut breach_reasons = Vec::new();
    let Some(rule) = materiality.filter(|_| sample_size > 0) else {
        return breach_reasons;
    };
    if let Some(limit) = rule.max_signed_aggregate_diff
        && abs_aggregate_diff > limit
    {
        breach_reasons.push(format!(
            "cohort '{cohort_id}' |signed_aggregate_diff| ({abs_aggregate_diff:.6e}) exceeds limit {limit:.6e}"
        ));
    }
    if let Some(limit) = rule.max_signed_aggregate_rel {
        if signed_aggregate_rel_omitted && abs_aggregate_diff > 0.0 {
            breach_reasons.push(format!(
                "cohort '{cohort_id}' signed_aggregate_rel omitted while max_signed_aggregate_rel ({limit:.6e}) is configured"
            ));
        } else if !signed_aggregate_rel_omitted && signed_aggregate_rel > limit {
            breach_reasons.push(format!(
                "cohort '{cohort_id}' signed_aggregate_rel ({signed_aggregate_rel:.6e}) exceeds limit {limit:.6e}"
            ));
        }
    }
    if let Some(limit) = rule.max_mean_signed_bias
        && mean_signed_bias.abs() > limit
    {
        breach_reasons.push(format!(
            "cohort '{cohort_id}' |mean_signed_bias| ({:.6e}) exceeds limit {limit:.6e}",
            mean_signed_bias.abs()
        ));
    }
    if let Some(limit) = rule.max_directional_fraction {
        let nonzero = positive_count + negative_count;
        if nonzero > 0 && sample_size >= 2 {
            let dominant_frac = positive_count.max(negative_count) as f64 / nonzero as f64;
            if dominant_frac > limit {
                breach_reasons.push(format!(
                    "cohort '{cohort_id}' directional_fraction ({dominant_frac:.4}, +{positive_count}/-{negative_count}) exceeds limit {limit:.4}"
                ));
            }
        }
    }
    breach_reasons
}

/// Reject empty or inconsistent `numerical_policy_hash` values before combining
/// scenario verification reports (`#852`).
pub fn check_consistent_policy_hashes<'a>(
    family: &str,
    expected_hash: &str,
    hashes: impl IntoIterator<Item = (usize, &'a str)>,
) -> Result<(), String> {
    for (idx, got) in hashes {
        if got.trim().is_empty() || got != expected_hash {
            return Err(format!(
                "{family} scenario[{idx}] numerical_policy_hash '{got}' does not match expected '{expected_hash}'"
            ));
        }
    }
    Ok(())
}

/// Merge per-scenario [`CohortBiasSummary`] values into a pooled summary with
/// explicit `worst_scenario` and omitted-measure reporting (`#852`).
pub fn merge_cohort_bias_summaries(
    cohort_id: impl Into<String>,
    summaries: &[&CohortBiasSummary],
    materiality: Option<&MaterialityRule>,
    fallback_ref_abs_sum: Option<f64>,
) -> CohortBiasSummary {
    let cohort_id = cohort_id.into();
    if summaries.is_empty() {
        return CohortBiasAccumulator::new(true).finish(cohort_id, None);
    }
    if summaries.len() == 1 {
        let mut single = summaries[0].clone();
        single.cohort_id = cohort_id;
        return single;
    }

    let (mut signed_acc, mut ref_acc, mut ws_sum_abs_acc) = (
        ExactF64Sum::default(),
        ExactF64Sum::default(),
        ExactF64Sum::default(),
    );
    let (mut all_have_ref, mut ws_pct_omitted, mut any_breached) = (true, false, false);
    let (mut ws_max_abs_agg, mut max_abs_error) = (0.0_f64, 0.0_f64);
    let (mut ws_p50, mut ws_p95, mut ws_p99) = (0.0_f64, 0.0_f64, 0.0_f64);
    let (mut sample_size, mut positive_count, mut negative_count, mut zero_count) = (0, 0, 0, 0);
    let (mut individual_failures, mut non_empty_count) = (0usize, 0usize);
    let mut reasons = BTreeSet::new();
    let mut worst_record_id: Option<String> = None;
    let mut sole_non_empty: Option<&CohortBiasSummary> = None;

    for &cb in summaries {
        sample_size += cb.sample_size;
        positive_count += cb.positive_count;
        negative_count += cb.negative_count;
        zero_count += cb.zero_count;
        individual_failures += cb.individual_failures;
        any_breached |= cb.materiality_breached;
        signed_acc.add(cb.signed_aggregate_diff);
        match cb.reference_abs_sum {
            Some(r) if r.is_finite() && r >= 0.0 => ref_acc.add(r),
            _ => all_have_ref = false,
        }
        let replace = match (cb.max_abs_error.is_finite(), max_abs_error.is_finite()) {
            (false, true) => true,
            (true, false) => false,
            _ if cb.max_abs_error > max_abs_error => true,
            _ if cb.max_abs_error == max_abs_error => match (&cb.worst_record_id, &worst_record_id)
            {
                (Some(a), Some(b)) => a < b,
                (Some(_), None) => true,
                _ => false,
            },
            _ => false,
        };
        if replace {
            max_abs_error = cb.max_abs_error;
            worst_record_id = cb.worst_record_id.clone();
        }
        let (sc_max_agg, sc_sum_agg) = cb
            .worst_scenario
            .as_ref()
            .map_or((cb.abs_aggregate_diff, cb.abs_aggregate_diff), |w| {
                (w.max_abs_aggregate_diff, w.sum_scenario_abs_aggregate_diff)
            });
        ws_max_abs_agg = ws_max_abs_agg.max(sc_max_agg);
        ws_sum_abs_acc.add(sc_sum_agg);
        let (om, ps) = match &cb.worst_scenario {
            Some(w) => (
                w.percentiles_omitted,
                [w.p50_abs_error, w.p95_abs_error, w.p99_abs_error],
            ),
            None => (
                cb.percentiles_omitted,
                [
                    Some(cb.p50_abs_error),
                    Some(cb.p95_abs_error),
                    Some(cb.p99_abs_error),
                ],
            ),
        };
        ws_pct_omitted |= om;
        if cb.sample_size > 0 {
            non_empty_count += 1;
            sole_non_empty = Some(cb);
            if !om {
                ws_p50 = ws_p50.max(ps[0].unwrap_or(0.0));
                ws_p95 = ws_p95.max(ps[1].unwrap_or(0.0));
                ws_p99 = ws_p99.max(ps[2].unwrap_or(0.0));
            }
        }
        reasons.extend(cb.breach_reasons.iter().cloned());
    }

    let signed_aggregate_diff = signed_acc.to_f64();
    let abs_aggregate_diff = signed_aggregate_diff.abs();
    let mean_signed_bias = if sample_size > 0 {
        signed_aggregate_diff / sample_size as f64
    } else {
        0.0
    };
    let reference_abs_sum = if all_have_ref {
        Some(ref_acc.to_f64())
    } else {
        fallback_ref_abs_sum.filter(|r| r.is_finite() && *r >= 0.0)
    };
    let (signed_aggregate_rel, signed_aggregate_rel_omitted) = match reference_abs_sum {
        Some(r) if r > 0.0 => (abs_aggregate_diff / r, false),
        Some(_) if abs_aggregate_diff > 0.0 => (f64::INFINITY, false),
        Some(_) => (0.0, false),
        None if sample_size == 0 => (0.0, false),
        None => (0.0, true),
    };
    let (p50_abs_error, p95_abs_error, p99_abs_error, percentiles_omitted) = match non_empty_count {
        0 => (0.0, 0.0, 0.0, ws_pct_omitted),
        1 => {
            let s = sole_non_empty.expect("sole non-empty");
            (
                s.p50_abs_error,
                s.p95_abs_error,
                s.p99_abs_error,
                s.percentiles_omitted,
            )
        }
        _ => (0.0, 0.0, 0.0, true),
    };
    reasons.extend(evaluate_materiality_rule(
        &cohort_id,
        sample_size,
        abs_aggregate_diff,
        signed_aggregate_rel,
        signed_aggregate_rel_omitted,
        mean_signed_bias,
        positive_count,
        negative_count,
        materiality,
    ));
    let breach_reasons: Vec<String> = reasons.into_iter().collect();
    let materiality_breached = any_breached || !breach_reasons.is_empty();
    let worst_scenario = Some(WorstScenarioBiasSummary {
        max_abs_error,
        max_abs_aggregate_diff: ws_max_abs_agg,
        sum_scenario_abs_aggregate_diff: ws_sum_abs_acc.to_f64(),
        p50_abs_error: (!ws_pct_omitted).then_some(ws_p50),
        p95_abs_error: (!ws_pct_omitted).then_some(ws_p95),
        p99_abs_error: (!ws_pct_omitted).then_some(ws_p99),
        percentiles_omitted: ws_pct_omitted,
    });
    CohortBiasSummary {
        cohort_id,
        sample_size,
        max_abs_error,
        p50_abs_error,
        p95_abs_error,
        p99_abs_error,
        signed_aggregate_diff,
        abs_aggregate_diff,
        signed_aggregate_rel,
        mean_signed_bias,
        positive_count,
        negative_count,
        zero_count,
        worst_record_id,
        individual_failures,
        materiality_breached,
        breach_reasons,
        percentiles_omitted,
        reference_abs_sum,
        signed_aggregate_rel_omitted,
        worst_scenario,
    }
}

fn nearest_rank_percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    let clamped = idx.clamp(1, sorted.len());
    sorted[clamped - 1]
}

/// Evaluate aggregate materiality and directional bias over arbitrary records,
/// invoking `id_of` only once for the worst record (`NUM-03`).
pub(crate) fn evaluate_cohort_bias_by<T>(
    cohort_id: impl Into<String>,
    records: &[T],
    view: impl Fn(&T) -> (f64, f64, bool),
    id_of: impl Fn(&T) -> String,
    materiality: Option<&MaterialityRule>,
) -> CohortBiasSummary {
    let mut acc = CohortBiasAccumulator {
        sums: BiasSums::Float(0.0, 0.0),
        abs_errors: Some(Vec::with_capacity(records.len())),
        ..Default::default()
    };
    let mut worst_idx: Option<usize> = None;
    for (idx, rec) in records.iter().enumerate() {
        let (reference, actual, passed) = view(rec);
        let replace = (actual - reference).abs() > acc.max_abs_error || worst_idx.is_none();
        acc.push(reference, actual, passed, String::new);
        if replace {
            worst_idx = Some(idx);
        }
    }
    acc.worst_record_id = worst_idx.map(|i| id_of(&records[i]));
    acc.finish(cohort_id, materiality)
}

/// Evaluate aggregate materiality and directional bias over finite
/// `(record_id, reference, actual, individual_passed)` observations (`NUM-03`).
pub fn evaluate_cohort_bias(
    cohort_id: impl Into<String>,
    records: &[(String, f64, f64, bool)],
    materiality: Option<&MaterialityRule>,
) -> CohortBiasSummary {
    evaluate_cohort_bias_by(
        cohort_id,
        records,
        |r| (r.1, r.2, r.3),
        |r| r.0.clone(),
        materiality,
    )
}

/// Complete report for an ID-keyed deterministic series comparison (`NUM-02`,
/// `NUM-03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeterministicSeriesReport {
    pub metric_id: String,
    pub policy_version: String,
    pub policy_hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexpected_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nonfinite_ids: Vec<String>,
    pub individual_failures: usize,
    pub cohort_summaries: BTreeMap<String, CohortBiasSummary>,
    pub portfolio_summary: CohortBiasSummary,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_reasons: Vec<String>,
}

/// Compare two ID-keyed `f64` series under `policy`'s rule for `metric_id`
/// (`REQ-201`, `REQ-202`, `REQ-301`, `REQ-302`).
pub fn compare_deterministic_series(
    policy: &NumericalPolicy,
    metric_id: &str,
    cohorts: &BTreeMap<String, String>,
    references: &BTreeMap<String, f64>,
    actuals: &BTreeMap<String, f64>,
) -> Result<DeterministicSeriesReport, String> {
    let metric = policy.metric(metric_id)?;
    let is_bit_identical = match metric.kind {
        MetricKind::BitIdenticalF64 => true,
        MetricKind::ContinuousF64 => {
            if metric.deterministic.is_none() {
                return Err(format!(
                    "metric '{metric_id}' does not define a deterministic rule"
                ));
            }
            false
        }
        other => {
            return Err(format!(
                "metric '{metric_id}' has kind {other:?}, not deterministic floating-point"
            ));
        }
    };

    let missing_ids: Vec<String> = references
        .keys()
        .filter(|id| !actuals.contains_key(*id))
        .cloned()
        .collect();
    let unexpected_ids: Vec<String> = actuals
        .keys()
        .filter(|id| !references.contains_key(*id))
        .cloned()
        .collect();

    let mut nonfinite_ids = Vec::new();
    let mut individual_failures = 0usize;
    let mut failure_reasons = Vec::new();

    if !missing_ids.is_empty() {
        failure_reasons.push(format!(
            "missing {} expected record ID(s) (first: '{}')",
            missing_ids.len(),
            missing_ids[0]
        ));
    }
    if !unexpected_ids.is_empty() {
        failure_reasons.push(format!(
            "unexpected {} extra record ID(s) (first: '{}')",
            unexpected_ids.len(),
            unexpected_ids[0]
        ));
    }

    let mut finite_by_cohort: BTreeMap<String, Vec<(String, f64, f64, bool)>> = BTreeMap::new();
    let mut all_finite: Vec<(String, f64, f64, bool)> = Vec::new();

    for (id, &ref_val) in references {
        let Some(&act_val) = actuals.get(id) else {
            continue;
        };
        if !ref_val.is_finite() || !act_val.is_finite() {
            nonfinite_ids.push(id.clone());
            individual_failures += 1;
            continue;
        }
        let passed = if is_bit_identical {
            compare_bit_identical_f64(ref_val, act_val).is_passed()
        } else {
            let rule = metric.deterministic.as_ref().expect("checked above");
            compare_deterministic_value(rule, ref_val, act_val).is_passed()
        };
        if !passed {
            individual_failures += 1;
        }
        let cohort_key = cohorts
            .get(id)
            .cloned()
            .unwrap_or_else(|| DEFAULT_COHORT_ID.to_string());
        let entry = (id.clone(), ref_val, act_val, passed);
        finite_by_cohort
            .entry(cohort_key)
            .or_default()
            .push(entry.clone());
        all_finite.push(entry);
    }

    if !nonfinite_ids.is_empty() {
        failure_reasons.push(format!(
            "non-finite value(s) in {} record(s) (first: '{}')",
            nonfinite_ids.len(),
            nonfinite_ids[0]
        ));
    }
    if individual_failures > nonfinite_ids.len() {
        failure_reasons.push(format!(
            "{} finite record(s) breached deterministic tolerance for metric '{metric_id}'",
            individual_failures - nonfinite_ids.len()
        ));
    }

    let mat = metric.materiality.as_ref();
    let mut cohort_summaries = BTreeMap::new();
    for (cohort_key, recs) in &finite_by_cohort {
        let summary = evaluate_cohort_bias(cohort_key.clone(), recs, mat);
        if summary.materiality_breached {
            failure_reasons.extend(summary.breach_reasons.iter().cloned());
        }
        cohort_summaries.insert(cohort_key.clone(), summary);
    }

    let portfolio_summary = evaluate_cohort_bias(PORTFOLIO_COHORT_ID, &all_finite, mat);
    if portfolio_summary.materiality_breached {
        for reason in &portfolio_summary.breach_reasons {
            if !failure_reasons.contains(reason) {
                failure_reasons.push(reason.clone());
            }
        }
    }

    let passed = missing_ids.is_empty()
        && unexpected_ids.is_empty()
        && nonfinite_ids.is_empty()
        && individual_failures == 0
        && !portfolio_summary.materiality_breached
        && cohort_summaries.values().all(|c| !c.materiality_breached);

    Ok(DeterministicSeriesReport {
        metric_id: metric_id.to_string(),
        policy_version: policy.policy_version.clone(),
        policy_hash: policy.policy_hash.clone(),
        missing_ids,
        unexpected_ids,
        nonfinite_ids,
        individual_failures,
        cohort_summaries,
        portfolio_summary,
        passed,
        failure_reasons,
    })
}

// ============================================================================
// Independent-Draw Statistical Equivalence (NUM-02, REQ-203)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StatisticalEquivalenceOutcome {
    Equivalent,
    NotEquivalent { reason: String },
    Inconclusive { reason: String },
    FailedNonFinite { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatisticalEquivalenceReport {
    pub metric_id: String,
    pub method: UncertaintyMethod,
    pub reference_n: usize,
    pub actual_n: usize,
    pub reference_mean: f64,
    pub actual_mean: f64,
    pub diff_mean: f64,
    pub standard_error: f64,
    pub degrees_of_freedom: f64,
    pub critical_value: f64,
    pub ci_lower: f64,
    pub ci_upper: f64,
    pub effective_margin: f64,
    pub outcome: StatisticalEquivalenceOutcome,
}

/// Evaluate two-one-sided equivalence (`TOST`) on independent Monte Carlo draw
/// vectors (`NUM-02`, `REQ-203`).
pub fn compare_independent_draws(
    metric_id: &str,
    rule: &IndependentDrawRule,
    reference: &[f64],
    actual: &[f64],
) -> Result<StatisticalEquivalenceReport, String> {
    rule.validate(metric_id)?;

    if let Some((idx, v)) = reference
        .iter()
        .copied()
        .enumerate()
        .find(|(_, v)| !v.is_finite())
    {
        return Ok(StatisticalEquivalenceReport {
            metric_id: metric_id.to_string(),
            method: rule.uncertainty_method,
            reference_n: reference.len(),
            actual_n: actual.len(),
            reference_mean: f64::NAN,
            actual_mean: f64::NAN,
            diff_mean: f64::NAN,
            standard_error: f64::NAN,
            degrees_of_freedom: 0.0,
            critical_value: f64::NAN,
            ci_lower: f64::NAN,
            ci_upper: f64::NAN,
            effective_margin: f64::NAN,
            outcome: StatisticalEquivalenceOutcome::FailedNonFinite {
                reason: format!("non-finite reference sample at index {idx}: {v}"),
            },
        });
    }
    if let Some((idx, v)) = actual
        .iter()
        .copied()
        .enumerate()
        .find(|(_, v)| !v.is_finite())
    {
        return Ok(StatisticalEquivalenceReport {
            metric_id: metric_id.to_string(),
            method: rule.uncertainty_method,
            reference_n: reference.len(),
            actual_n: actual.len(),
            reference_mean: mean(reference),
            actual_mean: f64::NAN,
            diff_mean: f64::NAN,
            standard_error: f64::NAN,
            degrees_of_freedom: 0.0,
            critical_value: f64::NAN,
            ci_lower: f64::NAN,
            ci_upper: f64::NAN,
            effective_margin: f64::NAN,
            outcome: StatisticalEquivalenceOutcome::FailedNonFinite {
                reason: format!("non-finite actual sample at index {idx}: {v}"),
            },
        });
    }

    if rule.uncertainty_method == UncertaintyMethod::PairedTost && reference.len() != actual.len() {
        return Err(format!(
            "paired_tost for metric '{metric_id}' requires equal sample lengths, got {} vs {}",
            reference.len(),
            actual.len()
        ));
    }

    let ref_mean = mean(reference);
    let act_mean = mean(actual);
    let diff_mean = act_mean - ref_mean;
    let effective_margin =
        rule.equivalence_margin_abs + rule.equivalence_margin_rel * ref_mean.abs();

    if reference.len() < rule.min_sample_size || actual.len() < rule.min_sample_size {
        return Ok(StatisticalEquivalenceReport {
            metric_id: metric_id.to_string(),
            method: rule.uncertainty_method,
            reference_n: reference.len(),
            actual_n: actual.len(),
            reference_mean: ref_mean,
            actual_mean: act_mean,
            diff_mean,
            standard_error: f64::NAN,
            degrees_of_freedom: 0.0,
            critical_value: f64::NAN,
            ci_lower: f64::NAN,
            ci_upper: f64::NAN,
            effective_margin,
            outcome: StatisticalEquivalenceOutcome::Inconclusive {
                reason: format!(
                    "underpowered_sample_size: reference_n={}, actual_n={}, required>={}",
                    reference.len(),
                    actual.len(),
                    rule.min_sample_size
                ),
            },
        });
    }

    let (se, df) = match rule.uncertainty_method {
        UncertaintyMethod::PairedTost => {
            let diffs: Vec<f64> = actual
                .iter()
                .zip(reference.iter())
                .map(|(a, r)| a - r)
                .collect();
            let var = sample_variance(&diffs);
            let se = (var / diffs.len() as f64).sqrt();
            (se, (diffs.len() - 1) as f64)
        }
        UncertaintyMethod::WelchTost => {
            let v1 = sample_variance(reference) / reference.len() as f64;
            let v2 = sample_variance(actual) / actual.len() as f64;
            let sum = v1 + v2;
            let se = sum.sqrt();
            let denom = (v1 * v1) / ((reference.len() - 1) as f64)
                + (v2 * v2) / ((actual.len() - 1) as f64);
            let df = if denom > 0.0 {
                (sum * sum) / denom
            } else {
                (reference.len() + actual.len() - 2) as f64
            };
            (se, df)
        }
        UncertaintyMethod::NormalApproximationTost => {
            let v1 = sample_variance(reference) / reference.len() as f64;
            let v2 = sample_variance(actual) / actual.len() as f64;
            ((v1 + v2).sqrt(), f64::INFINITY)
        }
    };

    let crit = if df.is_infinite() {
        normal_quantile(rule.confidence_level)
    } else {
        student_t_quantile(rule.confidence_level, df)
    };
    let half_width = crit * se;
    let ci_lower = diff_mean - half_width;
    let ci_upper = diff_mean + half_width;

    let outcome = if ci_lower >= -effective_margin && ci_upper <= effective_margin {
        StatisticalEquivalenceOutcome::Equivalent
    } else if ci_lower > effective_margin || ci_upper < -effective_margin {
        StatisticalEquivalenceOutcome::NotEquivalent {
            reason: format!(
                "TOST CI [{ci_lower:.6e}, {ci_upper:.6e}] lies outside equivalence margin ±{effective_margin:.6e}"
            ),
        }
    } else {
        StatisticalEquivalenceOutcome::Inconclusive {
            reason: format!(
                "underpowered_or_borderline: TOST CI [{ci_lower:.6e}, {ci_upper:.6e}] overlaps ±{effective_margin:.6e}"
            ),
        }
    };

    Ok(StatisticalEquivalenceReport {
        metric_id: metric_id.to_string(),
        method: rule.uncertainty_method,
        reference_n: reference.len(),
        actual_n: actual.len(),
        reference_mean: ref_mean,
        actual_mean: act_mean,
        diff_mean,
        standard_error: se,
        degrees_of_freedom: df,
        critical_value: crit,
        ci_lower,
        ci_upper,
        effective_margin,
        outcome,
    })
}

fn mean(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        return f64::NAN;
    }
    xs.iter().sum::<f64>() / xs.len() as f64
}

fn sample_variance(xs: &[f64]) -> f64 {
    if xs.len() < 2 {
        return 0.0;
    }
    let m = mean(xs);
    xs.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / (xs.len() - 1) as f64
}

/// Acklam's rational approximation for the inverse standard normal CDF.
fn normal_quantile(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    const P_LOW: f64 = 0.02425;
    const P_HIGH: f64 = 1.0 - P_LOW;

    if p < P_LOW {
        let q = (-2.0 * crate::common::det_math::ln(p)).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= P_HIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * crate::common::det_math::ln(1.0 - p)).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}

/// Student-t quantile for `p in (0.5, 1.0)` and `df >= 1.0` using exact forms
/// for `df <= 2` and a 4-term Cornish–Fisher expansion for `df > 2`.
fn student_t_quantile(p: f64, df: f64) -> f64 {
    if (df - 1.0).abs() < 1e-12 {
        return (std::f64::consts::PI * (p - 0.5)).tan();
    }
    if (df - 2.0).abs() < 1e-12 {
        let u = 2.0 * p - 1.0;
        return (2.0 * u * u / (1.0 - u * u)).sqrt();
    }
    let z = normal_quantile(p);
    let z2 = z * z;
    let z3 = z2 * z;
    let z5 = z3 * z2;
    let z7 = z5 * z2;
    let z9 = z7 * z2;
    let g1 = (z3 + z) / 4.0;
    let g2 = (5.0 * z5 + 16.0 * z3 + 3.0 * z) / 96.0;
    let g3 = (3.0 * z7 + 19.0 * z5 + 17.0 * z3 - 15.0 * z) / 384.0;
    let g4 = (79.0 * z9 + 776.0 * z7 + 1482.0 * z5 - 1920.0 * z3 - 945.0 * z) / 92160.0;
    z + g1 / df + g2 / (df * df) + g3 / (df * df * df) + g4 / (df * df * df * df)
}

// ============================================================================
// Manifest Verification Summary & Control Catalog Definitions (NUM-01..03)
// ============================================================================

/// Summary of end-of-run numerical verification checks persisted on
/// [`super::manifest::RunManifest`] (`#642` NUM-01..03).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NumericalVerificationReport {
    pub policy_version: String,
    pub policy_hash: String,
    pub nonfinite_values_detected: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series_reports: Vec<DeterministicSeriesReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub draw_reports: Vec<StatisticalEquivalenceReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<String>,
}

/// Built-in `ControlDefinition`s for `#642` (`NUM-01`, `NUM-02`, `NUM-03`),
/// activated in `ControlCatalog` `v2026.12.4`.
pub fn numerical_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::{EndOfRun, Preflight};
    use ControlScope::Run;
    [
        (
            "NUM-01",
            "model_governance",
            "Freeze versioned numerical policy before execution; reject unknown metrics, exact/bit-identity overrides, and ungoverned tolerance relaxation",
            Run,
            Preflight,
            "numerical_policy_frozen_without_unknown_or_relaxed_production_rules",
            &["numerical_policy_frozen"][..],
        ),
        (
            "NUM-02",
            "valuation_actuary",
            "Reject non-finite values and enforce exact ID bijection, combined deterministic tolerances, and statistical equivalence margins",
            Run,
            EndOfRun,
            "zero_nonfinite_values_and_deterministic_or_draw_comparisons_valid",
            &["numerical_comparison_evidence"][..],
        ),
        (
            "NUM-03",
            "valuation_actuary",
            "Enforce cohort and portfolio aggregate materiality and directional bias limits independently of per-record tolerance",
            Run,
            EndOfRun,
            "zero_cohort_or_portfolio_materiality_or_systematic_bias_breaches",
            &["numerical_bias_audit"][..],
        ),
    ]
    .into_iter()
    .map(
        |(id, owner, purpose, scope, frequency, rule, ev)| ControlDefinition {
            control_id: id.into(),
            owner_role: owner.into(),
            business_purpose: purpose.into(),
            applicable_products: ProductApplicability::All,
            applicable_bases: BasisApplicability::All,
            scope,
            frequency,
            severity: ControlSeverity::Required,
            comparison_rule: rule.into(),
            required_evidence: ev.iter().map(|s| (*s).into()).collect(),
        },
    )
    .collect()
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::*;
    use crate::common::controls::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    fn fixture_policy(abs_tol: f64, rel_tol: f64, max_agg_diff: Option<f64>) -> NumericalPolicy {
        let mut metrics = BTreeMap::new();
        metrics.insert(
            "fixture_reserve".to_string(),
            MetricComparisonPolicy {
                metric_id: "fixture_reserve".to_string(),
                kind: MetricKind::ContinuousF64,
                units: MetricUnit::CurrencyMajorUnits,
                precision: PrecisionClass::Float64,
                kernel: KernelClass::CpuF64,
                scale: ToleranceScale::PerRecord,
                deterministic: Some(DeterministicRule {
                    abs_tol,
                    rel_tol,
                    zero_band: None,
                }),
                independent_draw: None,
                materiality: Some(MaterialityRule {
                    max_signed_aggregate_diff: max_agg_diff,
                    max_signed_aggregate_rel: None,
                    max_mean_signed_bias: None,
                    max_directional_fraction: None,
                }),
                bit_identity_locked: false,
            },
        );
        NumericalPolicy::try_new("fixture-1", metrics).expect("valid fixture policy")
    }

    fn research_exc(allow_relaxed: bool) -> ResearchExceptionConfig {
        ResearchExceptionConfig {
            actor: "validator@example.com".to_string(),
            reason: "Approved research numerical tolerance sweep".to_string(),
            scope: "NUM-01".to_string(),
            approved_at: DateTime::from_timestamp(1_765_555_200, 0).unwrap(),
            allow_incomplete_distributions: false,
            allow_unsupported_assumptions: false,
            allow_relaxed_numerical_policy: allow_relaxed,
        }
    }

    #[test]
    fn acceptance_1_boundary_missing_id_nonfinite_and_exact_guards() {
        let rule = DeterministicRule {
            abs_tol: 0.01,
            rel_tol: 0.0,
            zero_band: None,
        };
        assert!(compare_deterministic_value(&rule, 0.0, 0.01).is_passed());
        assert!(!compare_deterministic_value(&rule, 0.0, 0.011).is_passed());
        assert!(compare_deterministic_value(&rule, 100.0, 100.009).is_passed());
        assert!(!compare_deterministic_value(&rule, 100.0, 100.011).is_passed());
        assert!(matches!(
            compare_deterministic_value(&rule, 100.0, f64::NAN),
            DeterministicPointOutcome::FailedNonFinite { .. }
        ));
        assert!(matches!(
            compare_deterministic_value(&rule, f64::INFINITY, 100.0),
            DeterministicPointOutcome::FailedNonFinite { .. }
        ));

        // Combined zero_band vs relative tolerance.
        let combined = DeterministicRule {
            abs_tol: 0.01,
            rel_tol: 1e-3,
            zero_band: Some(5.0),
        };
        assert_eq!(combined.effective_tolerance(4.0), 0.01);
        assert!((combined.effective_tolerance(1000.0) - 1.01).abs() < 1e-12);

        // Exact comparators + fractional exposure refusal on discrete counts.
        assert!(compare_exact_id("POL_1", "POL_1").is_passed());
        assert!(!compare_exact_id("POL_1", "POL_2").is_passed());
        assert!(compare_exact_count(10, 10).is_passed());
        assert!(!compare_exact_count(10, 11).is_passed());
        assert_eq!(ensure_integer_count("policy_count", 10.0), Ok(10));
        assert!(ensure_integer_count("policy_count", 10.5).is_err());
        assert!(
            compare_exact_date(
                NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
                NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
            )
            .is_passed()
        );
        assert!(compare_exact_minor_units(12_345, 12_345).is_passed());
        assert!(!compare_exact_minor_units(12_345, 12_346).is_passed());
        assert!(compare_bit_identical_f64(1.0, 1.0).is_passed());
        assert!(!compare_bit_identical_f64(1.0, 1.0 + f64::EPSILON).is_passed());

        // Missing ID fails even when all matched values are exact.
        let policy = fixture_policy(0.01, 0.0, Some(1.0));
        let cohorts = BTreeMap::new();
        let refs = BTreeMap::from([("P1".into(), 100.0), ("P2".into(), 200.0)]);
        let acts = BTreeMap::from([("P1".into(), 100.0)]);
        let report =
            compare_deterministic_series(&policy, "fixture_reserve", &cohorts, &refs, &acts)
                .unwrap();
        assert!(!report.passed);
        assert_eq!(report.missing_ids, vec!["P2".to_string()]);
    }

    #[test]
    fn acceptance_2_systematic_bias_aggregate_breach_and_no_cross_cohort_netting() {
        // 1,000 items each at -0.005 pass individual abs_tol=0.01 yet sum to -5.0 (> 1.0).
        let policy = fixture_policy(0.01, 0.0, Some(1.0));
        let mut cohorts = BTreeMap::new();
        let mut refs = BTreeMap::new();
        let mut acts = BTreeMap::new();
        for i in 0..1_000 {
            let id = format!("P{i:04}");
            cohorts.insert(id.clone(), "cohort_a".to_string());
            refs.insert(id.clone(), 100.0);
            acts.insert(id, 99.995);
        }
        let report =
            compare_deterministic_series(&policy, "fixture_reserve", &cohorts, &refs, &acts)
                .unwrap();
        assert_eq!(report.individual_failures, 0);
        assert!(!report.passed);
        assert!(report.portfolio_summary.materiality_breached);
        assert!((report.portfolio_summary.signed_aggregate_diff + 5.0).abs() < 1e-9);
        assert_eq!(report.portfolio_summary.negative_count, 1_000);

        // Opposing cohort errors (+5.0 in cohort_a, -5.0 in cohort_b) cancel at
        // portfolio level (0.0) but MUST NOT net out at cohort scope.
        let mut mixed_cohorts = BTreeMap::new();
        let mut mixed_refs = BTreeMap::new();
        let mut mixed_acts = BTreeMap::new();
        for i in 0..1_000 {
            let id_a = format!("A{i:04}");
            mixed_cohorts.insert(id_a.clone(), "cohort_a".to_string());
            mixed_refs.insert(id_a.clone(), 100.0);
            mixed_acts.insert(id_a, 100.005);

            let id_b = format!("B{i:04}");
            mixed_cohorts.insert(id_b.clone(), "cohort_b".to_string());
            mixed_refs.insert(id_b.clone(), 100.0);
            mixed_acts.insert(id_b, 99.995);
        }
        let mixed_report = compare_deterministic_series(
            &policy,
            "fixture_reserve",
            &mixed_cohorts,
            &mixed_refs,
            &mixed_acts,
        )
        .unwrap();
        assert!(!mixed_report.passed);
        assert!(!mixed_report.portfolio_summary.materiality_breached);
        assert!(mixed_report.cohort_summaries["cohort_a"].materiality_breached);
        assert!(mixed_report.cohort_summaries["cohort_b"].materiality_breached);
    }

    #[test]
    fn acceptance_2_independent_draw_equivalence_inconclusive_and_nonfinite() {
        let rule = IndependentDrawRule {
            uncertainty_method: UncertaintyMethod::WelchTost,
            equivalence_margin_abs: 0.5,
            equivalence_margin_rel: 0.0,
            confidence_level: 0.95,
            min_sample_size: 10,
        };

        // Underpowered by sample size (< min_sample_size).
        let small =
            compare_independent_draws("stochastic_cte", &rule, &[10.0; 5], &[10.0; 5]).unwrap();
        assert!(matches!(
            small.outcome,
            StatisticalEquivalenceOutcome::Inconclusive { .. }
        ));

        // Underpowered by wide variance (CI overlaps margin ±0.5).
        let noisy_ref = vec![
            5.0, 15.0, 6.0, 14.0, 7.0, 13.0, 8.0, 12.0, 9.0, 11.0, 5.0, 15.0,
        ];
        let noisy_act = vec![
            5.1, 15.1, 6.1, 14.1, 7.1, 13.1, 8.1, 12.1, 9.1, 11.1, 5.1, 15.1,
        ];
        let noisy =
            compare_independent_draws("stochastic_cte", &rule, &noisy_ref, &noisy_act).unwrap();
        assert!(matches!(
            noisy.outcome,
            StatisticalEquivalenceOutcome::Inconclusive { .. }
        ));

        // Well-powered tight draw within margin -> Equivalent.
        let tight_ref: Vec<f64> = (0..40).map(|i| 100.0 + (i % 3) as f64 * 0.01).collect();
        let tight_act: Vec<f64> = (0..40).map(|i| 100.02 + (i % 3) as f64 * 0.01).collect();
        let eq =
            compare_independent_draws("stochastic_cte", &rule, &tight_ref, &tight_act).unwrap();
        assert_eq!(eq.outcome, StatisticalEquivalenceOutcome::Equivalent);

        // Clearly shifted mean outside margin -> NotEquivalent.
        let shifted_act: Vec<f64> = tight_ref.iter().map(|x| x + 2.0).collect();
        let neq =
            compare_independent_draws("stochastic_cte", &rule, &tight_ref, &shifted_act).unwrap();
        assert!(matches!(
            neq.outcome,
            StatisticalEquivalenceOutcome::NotEquivalent { .. }
        ));

        // Non-finite fails immediately.
        let mut bad = tight_act;
        bad[7] = f64::NAN;
        let nf = compare_independent_draws("stochastic_cte", &rule, &tight_ref, &bad).unwrap();
        assert!(matches!(
            nf.outcome,
            StatisticalEquivalenceOutcome::FailedNonFinite { .. }
        ));
    }

    #[test]
    fn toml_override_governance_immutability_and_replay_reconstruction() {
        let base = NumericalPolicy::default_policy();
        base.verify_hash().expect("default hash verifies");

        // Unknown metric rejected.
        let unknown = base.apply_toml_override(
            "[metrics.made_up_metric.deterministic]\nabs_tol = 1e-8\nrel_tol = 1e-10\n",
            None,
        );
        assert!(unknown.is_err());

        // Unknown TOML field rejected.
        let unknown_field = base.apply_toml_override(
            "bogus = 1\n[metrics.statutory_reserve.deterministic]\nabs_tol = 1e-8\nrel_tol = 1e-10\n",
            None,
        );
        assert!(unknown_field.is_err());

        // Bit-identity and exact metrics cannot be overridden even under research_exception.
        let exc = research_exc(true);
        let bit_tamper = base.apply_toml_override(
            "[metrics.golden_bit_identity.deterministic]\nabs_tol = 1e-12\nrel_tol = 0.0\n",
            Some(&exc),
        );
        assert!(bit_tamper.is_err());
        let exact_tamper = base.apply_toml_override(
            "[metrics.policy_count.materiality]\nmax_signed_aggregate_diff = 1.0\n",
            Some(&exc),
        );
        assert!(exact_tamper.is_err());

        // Tightening a continuous metric succeeds on production runs without research_exception.
        let tightened = base
            .apply_toml_override(
                "policy_version = \"2026.12.1-tight\"\n[metrics.statutory_reserve.deterministic]\nabs_tol = 1e-8\nrel_tol = 1e-10\n",
                None,
            )
            .expect("tightening allowed");
        assert!(tightened.relaxed_metrics.is_empty());
        assert_ne!(tightened.policy_hash, base.policy_hash);
        let replayed = NumericalPolicy::from_manifest_snapshot(&tightened).expect("replay ok");
        assert_eq!(replayed, tightened);

        // Tampering with manifest snapshot fails verify_hash / from_manifest_snapshot.
        let mut tampered = tightened.clone();
        tampered
            .metrics
            .get_mut("statutory_reserve")
            .unwrap()
            .deterministic
            .as_mut()
            .unwrap()
            .abs_tol = 50.0;
        assert!(NumericalPolicy::from_manifest_snapshot(&tampered).is_err());

        // Relaxing a tolerance fails without research_exception and fails if flag is false.
        let relax_toml =
            "[metrics.statutory_reserve.deterministic]\nabs_tol = 0.5\nrel_tol = 1e-9\n";
        assert!(base.apply_toml_override(relax_toml, None).is_err());
        assert!(
            base.apply_toml_override(relax_toml, Some(&research_exc(false)))
                .is_err()
        );

        // Relaxing succeeds with allow_relaxed_numerical_policy = true and records relaxed_metrics.
        let relaxed = base
            .apply_toml_override(relax_toml, Some(&exc))
            .expect("governed relaxation allowed");
        assert_eq!(
            relaxed.relaxed_metrics,
            vec!["statutory_reserve".to_string()]
        );
        assert!(relaxed.override_file_hash.is_some());
    }

    #[test]
    fn acceptance_3_control_catalog_pass_fail_and_missing_evidence() {
        let cat = ControlCatalog::current();
        assert_eq!(cat.catalog_version, "2026.12.19");
        assert_eq!(cat.controls.len(), 61);

        let mut inputs = BTreeMap::new();
        let mut ev = EvidenceBag::new();
        for def in &cat.controls {
            inputs.insert(
                def.control_id.clone(),
                ControlCheckInput::Evaluate(ControlOutcome::Passed),
            );
            for k in &def.required_evidence {
                ev.insert(k.clone());
            }
        }
        let pass = cat.evaluate(&inputs, &ev);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &pass, None),
            PublicationStatus::Eligible
        );

        // Deliberate NUM-03 failure -> Blocked; governed research_exception -> ResearchOnly.
        inputs.insert(
            "NUM-03".to_string(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "1000 x -0.005 = -5.0 breaches aggregate limit 1.0".to_string(),
            }),
        );
        let fail = cat.evaluate(&inputs, &ev);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &fail, None),
            PublicationStatus::Blocked
        );
        let exc = ResearchExceptionConfig {
            scope: "NUM-03".to_string(),
            ..research_exc(true)
        };
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &fail, Some(&exc)),
            PublicationStatus::ResearchOnly
        );

        // Missing evidence on NUM-02 -> NotEvaluated -> Blocked.
        inputs.insert(
            "NUM-03".to_string(),
            ControlCheckInput::Evaluate(ControlOutcome::Passed),
        );
        let mut missing_ev = EvidenceBag::new();
        for def in &cat.controls {
            for k in &def.required_evidence {
                if k != "numerical_comparison_evidence" {
                    missing_ev.insert(k.clone());
                }
            }
        }
        let missing_report = cat.evaluate(&inputs, &missing_ev);
        assert_eq!(missing_report.summary.not_evaluated_required_count, 1);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &missing_report, None),
            PublicationStatus::Blocked
        );
    }

    #[test]
    fn evaluate_cohort_bias_by_matches_eager_worst_record() {
        use std::cell::Cell;

        let calls = Cell::new(0usize);
        let empty: [(&str, f64, f64, bool); 0] = [];
        let empty_summary = evaluate_cohort_bias_by(
            "empty",
            &empty,
            |r| (r.1, r.2, r.3),
            |r| {
                calls.set(calls.get() + 1);
                r.0.to_string()
            },
            None,
        );
        assert_eq!(calls.get(), 0);
        assert_eq!(empty_summary.cohort_id, "empty");
        assert_eq!(empty_summary.sample_size, 0);
        assert_eq!(empty_summary.worst_record_id, None);
        assert_eq!(empty_summary.max_abs_error, 0.0);
        assert_eq!(empty_summary.p50_abs_error, 0.0);
        assert_eq!(empty_summary.p95_abs_error, 0.0);
        assert_eq!(empty_summary.p99_abs_error, 0.0);
        assert_eq!(empty_summary.signed_aggregate_diff, 0.0);
        assert_eq!(empty_summary.abs_aggregate_diff, 0.0);
        assert_eq!(empty_summary.signed_aggregate_rel, 0.0);
        assert_eq!(empty_summary.mean_signed_bias, 0.0);
        assert_eq!(empty_summary.individual_failures, 0);
        assert!(!empty_summary.materiality_breached);

        let ties = [
            ("first_tie", 10.0, 12.0, true),
            ("second_tie", 10.0, 8.0, false),
            ("smaller", 10.0, 11.0, true),
        ];
        calls.set(0);
        let tie_summary = evaluate_cohort_bias_by(
            "ties",
            &ties,
            |r| (r.1, r.2, r.3),
            |r| {
                calls.set(calls.get() + 1);
                r.0.to_string()
            },
            None,
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(tie_summary.sample_size, 3);
        assert_eq!(tie_summary.worst_record_id.as_deref(), Some("first_tie"));
        assert_eq!(tie_summary.max_abs_error, 2.0);
        assert_eq!(tie_summary.p50_abs_error, 2.0);
        assert_eq!(tie_summary.p95_abs_error, 2.0);
        assert_eq!(tie_summary.p99_abs_error, 2.0);
        assert_eq!(tie_summary.signed_aggregate_diff, 1.0);
        assert_eq!(tie_summary.abs_aggregate_diff, 1.0);
        assert_eq!(tie_summary.signed_aggregate_rel, 1.0 / 30.0);
        assert_eq!(tie_summary.mean_signed_bias, 1.0 / 3.0);
        assert_eq!(tie_summary.positive_count, 2);
        assert_eq!(tie_summary.negative_count, 1);
        assert_eq!(tie_summary.zero_count, 0);
        assert_eq!(tie_summary.individual_failures, 1);
        assert!(!tie_summary.materiality_breached);

        let owned_ties: Vec<(String, f64, f64, bool)> = ties
            .iter()
            .map(|&(id, r, a, p)| (id.to_string(), r, a, p))
            .collect();
        assert_eq!(tie_summary, evaluate_cohort_bias("ties", &owned_ties, None));

        let nan_first = [
            ("nan_first", 10.0, f64::NAN, false),
            ("finite_second", 10.0, 15.0, false),
        ];
        calls.set(0);
        let nf = evaluate_cohort_bias_by(
            "nan_first",
            &nan_first,
            |r| (r.1, r.2, r.3),
            |r| {
                calls.set(calls.get() + 1);
                r.0.to_string()
            },
            None,
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(nf.worst_record_id.as_deref(), Some("nan_first"));
        assert!(nf.max_abs_error.is_nan());
        assert_eq!(nf.individual_failures, 2);
        assert_eq!(nf.positive_count, 1);
        assert_eq!(nf.zero_count, 1);

        let finite_first = [
            ("finite_first", 10.0, 15.0, false),
            ("nan_second", 10.0, f64::NAN, false),
        ];
        calls.set(0);
        let ff = evaluate_cohort_bias_by(
            "finite_first",
            &finite_first,
            |r| (r.1, r.2, r.3),
            |r| {
                calls.set(calls.get() + 1);
                r.0.to_string()
            },
            None,
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(ff.worst_record_id.as_deref(), Some("finite_first"));
        assert_eq!(ff.max_abs_error, 5.0);
        assert_eq!(ff.individual_failures, 2);
        assert_eq!(ff.positive_count, 1);
        assert_eq!(ff.zero_count, 1);
    }

    #[test]
    fn cohort_bias_accumulator_bitwise_merge_and_percentiles_omitted() {
        let recs = [
            ("a".into(), 100.0, 100.0, true),
            ("b".into(), 100.0, 100.0, true),
            ("c".into(), 100.0, 100.25, false),
            ("d".into(), 100.0, 99.75, false),
            ("e".into(), 100.0, 100.0001, true),
        ];
        let rule = MaterialityRule {
            max_signed_aggregate_diff: Some(0.01),
            max_signed_aggregate_rel: None,
            max_mean_signed_bias: None,
            max_directional_fraction: None,
        };
        let batch = evaluate_cohort_bias("c", &recs, Some(&rule));
        assert!(!batch.percentiles_omitted);
        assert!(
            !serde_json::to_string(&batch)
                .unwrap()
                .contains("percentiles_omitted")
        );
        let mut acc = CohortBiasAccumulator::new(true);
        for (id, r, a, p) in &recs {
            acc.push(*r, *a, *p, || id.clone());
        }
        assert_eq!(
            serde_json::to_vec(&acc.finish("c", Some(&rule))).unwrap(),
            serde_json::to_vec(&batch).unwrap()
        );
        let (mut a1, mut a2) = (
            CohortBiasAccumulator::new(false),
            CohortBiasAccumulator::new(false),
        );
        for (id, r, a, p) in &recs[..2] {
            a1.push(*r, *a, *p, || id.clone());
        }
        for (id, r, a, p) in &recs[2..] {
            a2.push(*r, *a, *p, || id.clone());
        }
        a1.merge(&a2);
        let inl = a1.finish("c", Some(&rule));
        assert!(inl.percentiles_omitted && inl.worst_record_id.as_deref() == Some("c"));
        assert_eq!(
            (inl.p50_abs_error, inl.p95_abs_error, inl.p99_abs_error),
            (0.0, 0.0, 0.0)
        );
        assert_eq!(
            (inl.sample_size, inl.materiality_breached),
            (batch.sample_size, batch.materiality_breached)
        );
        assert!(
            serde_json::to_string(&inl)
                .unwrap()
                .contains("\"percentiles_omitted\":true")
        );
    }

    #[test]
    fn exact_f64_sum_is_order_invariant_and_correctly_rounded() {
        let sum = |xs: &[f64]| {
            let mut s = ExactF64Sum::default();
            for &x in xs {
                s.add(x);
            }
            s.to_f64()
        };
        let mut s1 = ExactF64Sum::default();
        s1.add(1.0);
        let mut s2 = ExactF64Sum::default();
        for _ in 0..3 {
            s2.add(0.1);
        }
        s1.merge(&s2);
        let want = sum(&[0.1, 0.1, 0.1, 1.0]);
        assert_eq!(s1.to_f64().to_bits(), want.to_bits());
        assert_eq!(sum(&[1.0, 0.1, 0.1, 0.1]).to_bits(), want.to_bits());
        assert_eq!(sum(&[0.1, 1.0, 0.1, 0.1]).to_bits(), want.to_bits());
        let tiny = 2.0_f64.powi(-55);
        assert_eq!(sum(&[0.5, tiny, -0.5]), tiny);
        assert_eq!(sum(&[f64::MAX, f64::MAX, -f64::MAX]), f64::MAX);
        assert_eq!(sum(&[f64::MAX, f64::MAX]), f64::INFINITY);
        assert_eq!(sum(&[-f64::MAX, -f64::MAX]), f64::NEG_INFINITY);
        assert_eq!(sum(&[f64::MIN_POSITIVE, -f64::MIN_POSITIVE]), 0.0);
        let sub = f64::from_bits(1);
        assert_eq!(sum(&[1.0, sub, -1.0]), sub);
        assert_eq!(sum(&[-1.0, -0.5, -0.25]), -1.75);
        let h = 2.0_f64.powi(-53);
        assert_eq!(sum(&[1.0, h]), 1.0);
        assert_eq!(sum(&[1.0, 3.0 * h]), 1.0 + 4.0 * h);

        // > 20,000 additions crossing EXACT_NORM_THRESHOLD (8,192) multiple times.
        let mut many = ExactF64Sum::default();
        for _ in 0..10_000 {
            many.add(1.0);
            many.add(-1.0);
        }
        many.add(tiny);
        assert_eq!(many.to_f64(), tiny);

        // Merge two sums whose combined add count exceeds EXACT_NORM_THRESHOLD.
        let mut left = ExactF64Sum::default();
        let mut right = ExactF64Sum::default();
        for _ in 0..5_000 {
            left.add(0.5);
            right.add(-0.5);
        }
        right.add(tiny);
        left.merge(&right);
        assert_eq!(left.to_f64(), tiny);
        let empty = ExactF64Sum::default();
        left.merge(&empty);
        assert_eq!(left.to_f64(), tiny);
    }

    #[test]
    fn exact_f64_sum_hierarchical_normalized_merges_do_not_overflow_and_are_order_invariant() {
        for val in [0.999_999_999_999_999_9_f64, -0.999_999_999_999_999_9_f64] {
            let mut month = ExactF64Sum::default();
            for _ in 0..8_192 {
                month.add(val);
            }
            let mut block = ExactF64Sum::default();
            for _ in 0..360 {
                block.merge(&month);
            }
            let mut extra_one = ExactF64Sum::default();
            extra_one.add(val);
            let mut extra_many = ExactF64Sum::default();
            for _ in 0..8_191 {
                extra_many.add(val);
            }

            let mut after_50 = ExactF64Sum::default();
            for i in 0..100 {
                after_50.merge(&block);
                if i == 49 {
                    after_50.merge(&extra_many);
                }
            }
            after_50.merge(&extra_one);

            let mut after_100 = ExactF64Sum::default();
            for _ in 0..100 {
                after_100.merge(&block);
            }
            after_100.merge(&extra_one);
            after_100.merge(&extra_many);

            assert_eq!(after_50.to_f64().to_bits(), after_100.to_f64().to_bits());
            let want = val * ((100 * 360 * 8_192 + 8_192) as f64);
            assert!((after_50.to_f64() - want).abs() <= 1e-6 * want.abs());
        }
    }

    #[test]
    fn try_for_each_canonical_matches_stable_sort_above_16_with_duplicates() {
        let items: Vec<(u32, usize)> = [9, 3, 7, 1, 5, 3, 8, 2, 7, 0, 4, 6, 3, 9, 1, 8, 2, 5, 0, 4]
            .into_iter()
            .enumerate()
            .map(|(orig_idx, k)| (k, orig_idx))
            .collect();
        assert_eq!(items.len(), 20);
        let mut expected = items.clone();
        expected.sort_by_key(|&(k, _)| k);
        let mut visited = Vec::new();
        try_for_each_canonical(
            &items,
            |&(k, _)| k,
            |&item| {
                visited.push(item);
                Ok::<(), ()>(())
            },
        )
        .unwrap();
        assert_eq!(visited, expected);
    }

    #[test]
    fn merge_cohort_bias_handles_unequal_sizes_inline_legacy_and_hashes() {
        // Unequal sample sizes: 100 zeros vs one 10 -> pooled omitted, worst_scenario = 10.
        let zeros: Vec<_> = (0..100)
            .map(|i| (format!("z{i}"), 1.0, 1.0, true))
            .collect();
        let s_zeros = evaluate_cohort_bias("s0", &zeros, None);
        let s_ten = evaluate_cohort_bias("s1", &[("t".into(), 100.0, 110.0, false)], None);
        let mu = merge_cohort_bias_summaries("all", &[&s_zeros, &s_ten], None, None);
        assert_eq!(
            mu,
            merge_cohort_bias_summaries("all", &[&s_ten, &s_zeros], None, None)
        );
        assert_eq!(
            (mu.sample_size, mu.max_abs_error, mu.p50_abs_error),
            (101, 10.0, 0.0)
        );
        let wmu = mu.worst_scenario.as_ref().unwrap();
        assert!(
            mu.percentiles_omitted && !wmu.percentiles_omitted && wmu.p50_abs_error == Some(10.0)
        );

        let e0 = CohortBiasAccumulator::new(false).finish("e0", None);
        let me = merge_cohort_bias_summaries("all", &[&e0, &e0], None, None);
        assert_eq!(me.sample_size, 0);
        let mut inl = CohortBiasAccumulator::new(false);
        inl.push(100.0, 102.0, false, || "i0".into());
        let mi = merge_cohort_bias_summaries("all", &[&inl.finish("s0", None), &s_ten], None, None);
        for m in [me, mi] {
            let w = m.worst_scenario.unwrap();
            assert!(m.percentiles_omitted && w.percentiles_omitted);
            assert_eq!(
                [w.p50_abs_error, w.p95_abs_error, w.p99_abs_error],
                [None; 3]
            );
        }

        // Legacy summary missing reference_abs_sum omits rel error and fails closed under rel limit.
        let mut legacy = s_ten;
        legacy.reference_abs_sum = None;
        let rel_rule = MaterialityRule {
            max_signed_aggregate_diff: None,
            max_signed_aggregate_rel: Some(0.01),
            max_mean_signed_bias: None,
            max_directional_fraction: None,
        };
        let ml = merge_cohort_bias_summaries("all", &[&legacy, &legacy], Some(&rel_rule), None);
        assert!(ml.signed_aggregate_rel_omitted && ml.materiality_breached);
        assert!(ml.breach_reasons.iter().any(|r| r.contains("omitted")));

        assert!(check_consistent_policy_hashes("pop", "abc", [(0, "abc"), (1, "abc")]).is_ok());
        assert!(check_consistent_policy_hashes("pop", "abc", [(0, "abc"), (1, "xyz")]).is_err());
        assert!(check_consistent_policy_hashes("pop", "abc", [(0, "")]).is_err());
    }
}
