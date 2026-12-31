//! Inforce Data Types and Validation
//!
//! Standalone types and validation for policy inforce data. This module defines
//! the relational data model for policies and their child records (fund buckets,
//! future: riders, reinsurance treaties), and provides validation that can be run
//! **before** any projection, illustration, or system run.
//!
//! # Data Model
//!
//! ```text
//! InforcePolicy (1:1 per policy_id)
//!     └── InforceBucket (many:1 per policy_id)
//! ```
//!
//! `policy_id` is a `u64` assigned by the user. It must be unique within any
//! dataset and should be invariant across runs to enable coherent tracking of
//! projection results over time.
//!
//! # Example
//!
//! ```rust
//! use flexible_engine::inforce::{InforceData, InforcePolicy, InforceBucket};
//!
//! let policies = vec![
//!     InforcePolicy { policy_id: 1, product_id: "ul_standard".into(), issue_age: 35,
//!         gender: "M".into(), risk_class: "NS".into(), face_amount: 500_000.0,
//!         annual_premium: 5_000.0, premium_mode: 1, issue_date: "2020-01-01".into() },
//! ];
//! let buckets = vec![
//!     InforceBucket::fixed_account(1, 1, 25_000.0, 0.04),
//! ];
//! let data = InforceData::new(policies, buckets);
//! let report = data.validate();
//! assert!(report.is_ok(), "Validation failed: {:?}", report.errors());
//! ```

use std::collections::{HashMap, HashSet};
use std::fmt;

use actuarial_math::error::{ActuarialError, ActuarialResult};

use super::types::AssetClass;

// ============================================================================
// Policy record
// ============================================================================

/// A single policy from the inforce extract.
///
/// One record per `policy_id`. Contains policy-level facts that are 1:1 with
/// the policy — everything else (fund buckets, riders, etc.) goes in child tables.
#[derive(Debug, Clone)]
pub struct InforcePolicy {
    /// Unique numeric identifier. User-assigned, invariant across runs.
    pub policy_id: u64,
    /// Product configuration identifier (e.g., "ul_standard", "iul_accumulation").
    pub product_id: String,
    /// Issue age of the insured.
    pub issue_age: u32,
    /// Gender of the insured.
    pub gender: String,
    /// Risk classification.
    pub risk_class: String,
    /// Face amount (death benefit).
    pub face_amount: f64,
    /// Annual premium.
    pub annual_premium: f64,
    /// Premium payment mode (1=annual, 4=quarterly, 12=monthly).
    pub premium_mode: u32,
    /// Issue date as ISO 8601 string (YYYY-MM-DD).
    ///
    /// No loan column: this reader feeds no projection, and live inforce
    /// carries its loans through `src/bin/rips-engine/contracts.rs`
    /// (`spec/ul-loans` O-5).
    pub issue_date: String,
}

// ============================================================================
// Bucket record
// ============================================================================

/// The kind of fund bucket. Determines which fields are populated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InforceBucketKind {
    /// Fixed holding bucket — premium staging area for IUL before buy-in.
    FixedHolding,
    /// Fixed account — traditional credited-rate account (UL or IUL).
    FixedAccount,
    /// Index-linked segment — locked during term, credited at maturity.
    IndexSegment,
    /// New money rate bucket — time-limited declared rate on a deposit.
    /// Credits a guaranteed rate for a specified duration, then rolls
    /// into the general fixed account at the portfolio rate.
    NewMoneyRate,
    /// VUL separate-account holding in one investment option (asset class).
    /// Carries a dollar `value` and an `asset_class`; one row per option. A
    /// policy's allocation is the value share across its SeparateAccount rows.
    /// Unlike the other kinds it does NOT become a `BucketedAccountValue` bucket
    /// — VUL projects a single account value at the allocation-weighted return.
    SeparateAccount,
}

impl InforceBucketKind {
    /// Parse from string (case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "FixedHolding" => Some(Self::FixedHolding),
            "FixedAccount" => Some(Self::FixedAccount),
            "IndexSegment" => Some(Self::IndexSegment),
            "NewMoneyRate" => Some(Self::NewMoneyRate),
            "SeparateAccount" => Some(Self::SeparateAccount),
            _ => None,
        }
    }
}

impl fmt::Display for InforceBucketKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FixedHolding => write!(f, "FixedHolding"),
            Self::FixedAccount => write!(f, "FixedAccount"),
            Self::IndexSegment => write!(f, "IndexSegment"),
            Self::NewMoneyRate => write!(f, "NewMoneyRate"),
            Self::SeparateAccount => write!(f, "SeparateAccount"),
        }
    }
}

/// A single fund bucket record from the inforce extract.
///
/// One record per bucket per policy. The `bucket_kind` determines which
/// fields are meaningful — index segment fields are ignored for fixed buckets.
#[derive(Debug, Clone)]
pub struct InforceBucket {
    /// Policy this bucket belongs to.
    pub policy_id: u64,
    /// Sequence number within the policy (for ordering, starts at 1).
    pub bucket_seq: u32,
    /// Bucket type — determines which fields are relevant.
    pub bucket_kind: InforceBucketKind,
    /// Current bucket value.
    pub value: f64,
    /// Current declared credited rate (annual). Relevant for FixedHolding and FixedAccount.
    pub credited_rate_annual: Option<f64>,
    // --- Index segment fields (only populated for IndexSegment) ---
    /// Unique segment identifier.
    pub segment_id: Option<String>,
    /// Original deposit value.
    pub deposit_value: Option<f64>,
    /// Policy month of deposit.
    pub deposit_month: Option<u32>,
    /// Segment term in months.
    pub term_months: Option<u32>,
    /// Cap rate.
    pub cap: Option<f64>,
    /// Participation rate.
    pub par_rate: Option<f64>,
    /// Floor rate.
    pub floor: Option<f64>,
    /// Index identifier.
    pub index_id: Option<String>,
    /// Whether the segment has already been settled.
    pub settled: Option<bool>,
    /// VUL investment option / asset class (only for `SeparateAccount`). The
    /// raw variant name (e.g. `"Equity"`); parsed via `AssetClass::parse`.
    pub asset_class: Option<String>,
}

impl InforceBucket {
    /// Convenience constructor for a fixed account bucket.
    pub fn fixed_account(policy_id: u64, seq: u32, value: f64, rate: f64) -> Self {
        Self {
            policy_id,
            bucket_seq: seq,
            bucket_kind: InforceBucketKind::FixedAccount,
            value,
            credited_rate_annual: Some(rate),
            segment_id: None,
            deposit_value: None,
            deposit_month: None,
            term_months: None,
            cap: None,
            par_rate: None,
            floor: None,
            index_id: None,
            settled: None,
            asset_class: None,
        }
    }

    /// Convenience constructor for a fixed holding bucket.
    pub fn fixed_holding(policy_id: u64, seq: u32, value: f64, rate: f64) -> Self {
        Self {
            policy_id,
            bucket_seq: seq,
            bucket_kind: InforceBucketKind::FixedHolding,
            value,
            credited_rate_annual: Some(rate),
            segment_id: None,
            deposit_value: None,
            deposit_month: None,
            term_months: None,
            cap: None,
            par_rate: None,
            floor: None,
            index_id: None,
            settled: None,
            asset_class: None,
        }
    }

    /// Convenience constructor for an index segment bucket.
    #[expect(clippy::too_many_arguments)]
    pub fn index_segment(
        policy_id: u64,
        seq: u32,
        segment_id: impl Into<String>,
        value: f64,
        deposit_value: f64,
        deposit_month: u32,
        term_months: u32,
        cap: f64,
        par_rate: f64,
        floor: f64,
        index_id: impl Into<String>,
        settled: bool,
    ) -> Self {
        Self {
            policy_id,
            bucket_seq: seq,
            bucket_kind: InforceBucketKind::IndexSegment,
            value,
            credited_rate_annual: None,
            segment_id: Some(segment_id.into()),
            deposit_value: Some(deposit_value),
            deposit_month: Some(deposit_month),
            term_months: Some(term_months),
            cap: Some(cap),
            par_rate: Some(par_rate),
            floor: Some(floor),
            index_id: Some(index_id.into()),
            settled: Some(settled),
            asset_class: None,
        }
    }

    /// Convenience constructor for a VUL separate-account holding (one option).
    pub fn separate_account(policy_id: u64, seq: u32, value: f64, asset_class: &str) -> Self {
        Self {
            policy_id,
            bucket_seq: seq,
            bucket_kind: InforceBucketKind::SeparateAccount,
            value,
            credited_rate_annual: None,
            segment_id: None,
            deposit_value: None,
            deposit_month: None,
            term_months: None,
            cap: None,
            par_rate: None,
            floor: None,
            index_id: None,
            settled: None,
            asset_class: Some(asset_class.to_string()),
        }
    }
}

/// Extract a VUL policy's separate-account total value and **allocation** (value
/// share per asset class) from its `SeparateAccount` buckets.
///
/// Returns `None` when the policy has no `SeparateAccount` buckets (i.e. it is
/// not a VUL separate-account policy) or when the total is non-positive. Buckets
/// whose `asset_class` does not parse are skipped (validation flags them
/// separately). The allocation sums to 1.0 across the represented classes.
pub fn separate_account_allocation(
    buckets: &[InforceBucket],
) -> Option<(f64, HashMap<AssetClass, f64>)> {
    let mut total = 0.0;
    let mut by_class: HashMap<AssetClass, f64> = HashMap::new();
    for b in buckets {
        if b.bucket_kind != InforceBucketKind::SeparateAccount {
            continue;
        }
        if let Some(class) = b.asset_class.as_deref().and_then(AssetClass::parse) {
            total += b.value;
            *by_class.entry(class).or_insert(0.0) += b.value;
        }
    }
    if by_class.is_empty() || total <= 0.0 {
        return None;
    }
    let allocation = by_class.into_iter().map(|(c, v)| (c, v / total)).collect();
    Some((total, allocation))
}

// ============================================================================
// Validation report
// ============================================================================

/// Severity level for validation findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ValidationSeverity {
    /// Informational — not an error, but noteworthy.
    Info,
    /// Warning — data is technically valid but may indicate a problem.
    Warning,
    /// Error — data constraint violated; cannot proceed to projection.
    Error,
}

impl fmt::Display for ValidationSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Info => write!(f, "INFO"),
            Self::Warning => write!(f, "WARN"),
            Self::Error => write!(f, "ERROR"),
        }
    }
}

/// A single validation finding.
#[derive(Debug, Clone)]
pub struct ValidationFinding {
    pub severity: ValidationSeverity,
    /// Which policy (if applicable).
    pub policy_id: Option<u64>,
    /// Short description of the finding.
    pub message: String,
}

impl fmt::Display for ValidationFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.policy_id {
            Some(pid) => write!(f, "[{}] policy {}: {}", self.severity, pid, self.message),
            None => write!(f, "[{}] {}", self.severity, self.message),
        }
    }
}

/// Results of inforce data validation.
#[derive(Debug)]
pub struct ValidationReport {
    /// All findings (errors, warnings, info).
    pub findings: Vec<ValidationFinding>,
    /// Count of policies validated.
    pub policy_count: usize,
    /// Count of buckets validated.
    pub bucket_count: usize,
}

impl ValidationReport {
    /// Returns only error-level findings.
    pub fn errors(&self) -> Vec<&ValidationFinding> {
        self.findings
            .iter()
            .filter(|f| f.severity == ValidationSeverity::Error)
            .collect()
    }

    /// Returns only warning-level findings.
    pub fn warnings(&self) -> Vec<&ValidationFinding> {
        self.findings
            .iter()
            .filter(|f| f.severity == ValidationSeverity::Warning)
            .collect()
    }

    /// True if there are no errors (warnings are allowed).
    pub fn is_ok(&self) -> bool {
        !self
            .findings
            .iter()
            .any(|f| f.severity == ValidationSeverity::Error)
    }

    /// Number of errors.
    pub fn error_count(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == ValidationSeverity::Error)
            .count()
    }

    /// Number of warnings.
    pub fn warning_count(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == ValidationSeverity::Warning)
            .count()
    }
}

impl fmt::Display for ValidationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Validation: {} policies, {} buckets, {} errors, {} warnings",
            self.policy_count,
            self.bucket_count,
            self.error_count(),
            self.warning_count()
        )?;
        for finding in &self.findings {
            writeln!(f, "  {}", finding)?;
        }
        Ok(())
    }
}

// ============================================================================
// Inforce data container
// ============================================================================

/// Container for inforce data: policies and their child records.
///
/// Holds the raw data and provides validation that can be run independently
/// of any projection engine, illustration system, or other downstream consumer.
#[derive(Debug)]
pub struct InforceData {
    pub policies: Vec<InforcePolicy>,
    pub buckets: Vec<InforceBucket>,
}

impl InforceData {
    /// Create a new inforce dataset.
    pub fn new(policies: Vec<InforcePolicy>, buckets: Vec<InforceBucket>) -> Self {
        Self { policies, buckets }
    }

    /// Number of policies.
    pub fn policy_count(&self) -> usize {
        self.policies.len()
    }

    /// Number of bucket records.
    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    /// Get buckets for a specific policy.
    ///
    /// Note: this scans `self.buckets` in O(B). When iterating across many
    /// policies, call [`Self::buckets_by_policy`] once (O(B) total) instead of
    /// calling this in a loop (which would be O(P × B)).
    pub fn buckets_for_policy(&self, policy_id: u64) -> Vec<&InforceBucket> {
        self.buckets
            .iter()
            .filter(|b| b.policy_id == policy_id)
            .collect()
    }

    /// Group all bucket records by `policy_id` in a single O(B) pass.
    pub fn buckets_by_policy(&self) -> HashMap<u64, Vec<&InforceBucket>> {
        let mut grouped: HashMap<u64, Vec<&InforceBucket>> =
            HashMap::with_capacity(self.policies.len());
        for b in &self.buckets {
            grouped.entry(b.policy_id).or_default().push(b);
        }
        grouped
    }

    /// Run all validation checks. Returns a report with findings.
    ///
    /// This is designed to be called **before** any projection or illustration.
    /// It checks:
    /// - `policy_id` uniqueness
    /// - Referential integrity (every bucket references an existing policy)
    /// - Required fields by bucket kind
    /// - Value range constraints
    /// - Structural constraints (e.g., duplicate bucket_seq within a policy)
    pub fn validate(&self) -> ValidationReport {
        let mut findings = Vec::new();

        self.check_policy_id_uniqueness(&mut findings);
        self.check_policy_fields(&mut findings);
        self.check_referential_integrity(&mut findings);
        self.check_bucket_seq_uniqueness(&mut findings);
        self.check_bucket_fields(&mut findings);
        self.check_bucket_values(&mut findings);

        ValidationReport {
            findings,
            policy_count: self.policies.len(),
            bucket_count: self.buckets.len(),
        }
    }

    // ── Individual checks ──────────────────────────────────────────

    fn check_policy_id_uniqueness(&self, findings: &mut Vec<ValidationFinding>) {
        let mut seen = HashSet::with_capacity(self.policies.len());
        for policy in &self.policies {
            if !seen.insert(policy.policy_id) {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(policy.policy_id),
                    message: "Duplicate policy_id".into(),
                });
            }
        }
    }

    fn check_policy_fields(&self, findings: &mut Vec<ValidationFinding>) {
        for p in &self.policies {
            if p.product_id.is_empty() {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(p.policy_id),
                    message: "Empty product_id".into(),
                });
            }
            if p.issue_age > 120 {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(p.policy_id),
                    message: format!("Issue age {} exceeds maximum 120", p.issue_age),
                });
            }
            if p.face_amount <= 0.0 || p.face_amount.is_nan() || p.face_amount.is_infinite() {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(p.policy_id),
                    message: format!("Invalid face_amount: {}", p.face_amount),
                });
            }
            if p.annual_premium < 0.0 || p.annual_premium.is_nan() || p.annual_premium.is_infinite()
            {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(p.policy_id),
                    message: format!("Invalid annual_premium: {}", p.annual_premium),
                });
            }
            if !matches!(p.premium_mode, 1 | 2 | 4 | 12) {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Warning,
                    policy_id: Some(p.policy_id),
                    message: format!(
                        "Unusual premium_mode: {} (expected 1, 2, 4, or 12)",
                        p.premium_mode
                    ),
                });
            }
        }
    }

    fn check_referential_integrity(&self, findings: &mut Vec<ValidationFinding>) {
        let policy_ids: HashSet<u64> = self.policies.iter().map(|p| p.policy_id).collect();
        for bucket in &self.buckets {
            if !policy_ids.contains(&bucket.policy_id) {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(bucket.policy_id),
                    message: format!(
                        "Bucket (seq {}) references non-existent policy_id",
                        bucket.bucket_seq
                    ),
                });
            }
        }
    }

    fn check_bucket_seq_uniqueness(&self, findings: &mut Vec<ValidationFinding>) {
        let mut seen: HashMap<u64, HashSet<u32>> = HashMap::new();
        for bucket in &self.buckets {
            let seqs = seen.entry(bucket.policy_id).or_default();
            if !seqs.insert(bucket.bucket_seq) {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(bucket.policy_id),
                    message: format!("Duplicate bucket_seq {}", bucket.bucket_seq),
                });
            }
        }
    }

    fn check_bucket_fields(&self, findings: &mut Vec<ValidationFinding>) {
        for b in &self.buckets {
            match b.bucket_kind {
                InforceBucketKind::FixedHolding | InforceBucketKind::FixedAccount => {
                    if b.credited_rate_annual.is_none() {
                        findings.push(ValidationFinding {
                            severity: ValidationSeverity::Error,
                            policy_id: Some(b.policy_id),
                            message: format!(
                                "Bucket seq {}: {} requires credited_rate_annual",
                                b.bucket_seq, b.bucket_kind
                            ),
                        });
                    }
                }
                InforceBucketKind::NewMoneyRate => {
                    let mut missing = Vec::new();
                    if b.credited_rate_annual.is_none() {
                        missing.push("credited_rate_annual");
                    }
                    if b.deposit_month.is_none() {
                        missing.push("deposit_month");
                    }
                    if b.term_months.is_none() {
                        missing.push("term_months");
                    }
                    if !missing.is_empty() {
                        findings.push(ValidationFinding {
                            severity: ValidationSeverity::Error,
                            policy_id: Some(b.policy_id),
                            message: format!(
                                "Bucket seq {}: NewMoneyRate missing required fields: {}",
                                b.bucket_seq,
                                missing.join(", ")
                            ),
                        });
                    }
                }
                InforceBucketKind::IndexSegment => {
                    let required_missing: Vec<&str> = [
                        ("segment_id", b.segment_id.is_none()),
                        ("deposit_value", b.deposit_value.is_none()),
                        ("deposit_month", b.deposit_month.is_none()),
                        ("term_months", b.term_months.is_none()),
                        ("cap", b.cap.is_none()),
                        ("par_rate", b.par_rate.is_none()),
                        ("floor", b.floor.is_none()),
                        ("index_id", b.index_id.is_none()),
                        ("settled", b.settled.is_none()),
                    ]
                    .iter()
                    .filter(|(_, missing)| *missing)
                    .map(|(name, _)| *name)
                    .collect();

                    if !required_missing.is_empty() {
                        findings.push(ValidationFinding {
                            severity: ValidationSeverity::Error,
                            policy_id: Some(b.policy_id),
                            message: format!(
                                "Bucket seq {}: IndexSegment missing required fields: {}",
                                b.bucket_seq,
                                required_missing.join(", ")
                            ),
                        });
                    }
                }
                InforceBucketKind::SeparateAccount => {
                    // VUL: requires an asset_class that parses to a known class.
                    let bad = match &b.asset_class {
                        None => true,
                        Some(s) => AssetClass::parse(s).is_none(),
                    };
                    if bad {
                        findings.push(ValidationFinding {
                            severity: ValidationSeverity::Error,
                            policy_id: Some(b.policy_id),
                            message: format!(
                                "Bucket seq {}: SeparateAccount requires a valid asset_class (got {:?})",
                                b.bucket_seq, b.asset_class
                            ),
                        });
                    }
                }
            }
        }
    }

    fn check_bucket_values(&self, findings: &mut Vec<ValidationFinding>) {
        for b in &self.buckets {
            if b.value.is_nan() || b.value.is_infinite() {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Error,
                    policy_id: Some(b.policy_id),
                    message: format!("Bucket seq {}: invalid value {}", b.bucket_seq, b.value),
                });
            }
            if b.value < 0.0 {
                findings.push(ValidationFinding {
                    severity: ValidationSeverity::Warning,
                    policy_id: Some(b.policy_id),
                    message: format!("Bucket seq {}: negative value {:.2}", b.bucket_seq, b.value),
                });
            }

            if let Some(rate) = b.credited_rate_annual {
                if rate.is_nan() || rate.is_infinite() {
                    findings.push(ValidationFinding {
                        severity: ValidationSeverity::Error,
                        policy_id: Some(b.policy_id),
                        message: format!(
                            "Bucket seq {}: invalid credited_rate_annual {}",
                            b.bucket_seq, rate
                        ),
                    });
                }
                if !(-0.10..=0.25).contains(&rate) {
                    findings.push(ValidationFinding {
                        severity: ValidationSeverity::Warning,
                        policy_id: Some(b.policy_id),
                        message: format!(
                            "Bucket seq {}: credited_rate_annual {:.4} outside typical range [-10%, 25%]",
                            b.bucket_seq, rate
                        ),
                    });
                }
            }

            if b.bucket_kind == InforceBucketKind::IndexSegment {
                if let Some(cap) = b.cap
                    && cap < 0.0
                {
                    findings.push(ValidationFinding {
                        severity: ValidationSeverity::Error,
                        policy_id: Some(b.policy_id),
                        message: format!("Bucket seq {}: negative cap {:.4}", b.bucket_seq, cap),
                    });
                }
                if let Some(par) = b.par_rate
                    && !(0.0..=2.0).contains(&par)
                {
                    findings.push(ValidationFinding {
                        severity: ValidationSeverity::Warning,
                        policy_id: Some(b.policy_id),
                        message: format!(
                            "Bucket seq {}: par_rate {:.4} outside typical range [0%, 200%]",
                            b.bucket_seq, par
                        ),
                    });
                }
                if let Some(floor) = b.floor
                    && let Some(cap) = b.cap
                    && floor > cap
                {
                    findings.push(ValidationFinding {
                        severity: ValidationSeverity::Error,
                        policy_id: Some(b.policy_id),
                        message: format!(
                            "Bucket seq {}: floor ({:.4}) exceeds cap ({:.4})",
                            b.bucket_seq, floor, cap
                        ),
                    });
                }
                if let Some(term) = b.term_months
                    && (term == 0 || term > 120)
                {
                    findings.push(ValidationFinding {
                        severity: ValidationSeverity::Warning,
                        policy_id: Some(b.policy_id),
                        message: format!(
                            "Bucket seq {}: unusual term_months {}",
                            b.bucket_seq, term
                        ),
                    });
                }
            }
        }
    }
}

// ============================================================================
// CSV Loading
// ============================================================================

use std::io::{BufRead, BufReader};
use std::path::Path;

/// Load policies from a CSV file (policies.csv format).
///
/// Expected columns: policy_id, product_id, issue_age, gender, risk_class,
/// face_amount, annual_premium, premium_mode, issue_date. Any further column
/// is ignored.
pub fn load_policies_csv(path: &Path) -> Result<Vec<InforcePolicy>, String> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("Cannot open policies file {:?}: {}", path, e))?;
    let reader = BufReader::new(file);
    let mut policies = Vec::new();

    for (i, line) in reader.lines().enumerate() {
        if i == 0 {
            continue; // skip header
        }
        let line = line.map_err(|e| format!("Line {}: {}", i + 1, e))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(',').collect();
        if f.len() < 9 {
            return Err(format!("Line {} has {} fields, expected 9", i + 1, f.len()));
        }
        let premium_mode_str = f[7].trim();
        let premium_mode = match premium_mode_str {
            "Annual" => 1,
            "Semi-Annual" | "SemiAnnual" => 2,
            "Quarterly" => 4,
            "Monthly" => 12,
            _ => premium_mode_str.parse::<u32>().map_err(|e| {
                format!(
                    "Line {} bad premium_mode '{}': {}",
                    i + 1,
                    premium_mode_str,
                    e
                )
            })?,
        };
        policies.push(InforcePolicy {
            policy_id: f[0]
                .trim()
                .parse()
                .map_err(|e| format!("Line {} bad policy_id: {}", i + 1, e))?,
            product_id: f[1].trim().to_string(),
            issue_age: f[2]
                .trim()
                .parse()
                .map_err(|e| format!("Line {} bad issue_age: {}", i + 1, e))?,
            gender: f[3].trim().to_string(),
            risk_class: f[4].trim().to_string(),
            face_amount: f[5]
                .trim()
                .parse()
                .map_err(|e| format!("Line {} bad face_amount: {}", i + 1, e))?,
            annual_premium: f[6]
                .trim()
                .parse()
                .map_err(|e| format!("Line {} bad annual_premium: {}", i + 1, e))?,
            premium_mode,
            issue_date: f[8].trim().to_string(),
        });
    }
    Ok(policies)
}

/// Load fund buckets from a CSV file (fund_buckets.csv format).
///
/// Expected columns: policy_id, bucket_seq, bucket_kind, value,
/// credited_rate_annual, segment_id, deposit_value, deposit_month,
/// term_months, cap, par_rate, floor, index_id, settled
pub fn load_buckets_csv(path: &Path) -> Result<Vec<InforceBucket>, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("Cannot open buckets file {:?}: {}", path, e))?;
    load_buckets_csv_bytes(&bytes)
}

/// Parse in-force buckets directly from raw CSV bytes so callers can pin the
/// exact bytes read without a second open (`#849`).
pub fn load_buckets_csv_bytes(bytes: &[u8]) -> Result<Vec<InforceBucket>, String> {
    let reader = BufReader::new(std::io::Cursor::new(bytes));
    let mut buckets = Vec::new();

    for (i, line) in reader.lines().enumerate() {
        if i == 0 {
            continue; // skip header
        }
        let line = line.map_err(|e| format!("Line {}: {}", i + 1, e))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(',').collect();
        if f.len() < 14 {
            return Err(format!(
                "Line {} has {} fields, expected 14",
                i + 1,
                f.len()
            ));
        }

        let parse_opt_f64 = |s: &str| -> Option<f64> {
            let s = s.trim();
            if s.is_empty() { None } else { s.parse().ok() }
        };
        let parse_opt_u32 = |s: &str| -> Option<u32> {
            let s = s.trim();
            if s.is_empty() { None } else { s.parse().ok() }
        };
        let parse_opt_str = |s: &str| -> Option<String> {
            let s = s.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let parse_opt_bool = |s: &str| -> Option<bool> {
            let s = s.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.eq_ignore_ascii_case("true") || s == "1")
            }
        };

        let bucket_kind = InforceBucketKind::parse(f[2].trim())
            .ok_or_else(|| format!("Line {} unknown bucket_kind '{}'", i + 1, f[2].trim()))?;

        buckets.push(InforceBucket {
            policy_id: f[0]
                .trim()
                .parse()
                .map_err(|e| format!("Line {} bad policy_id: {}", i + 1, e))?,
            bucket_seq: f[1]
                .trim()
                .parse()
                .map_err(|e| format!("Line {} bad bucket_seq: {}", i + 1, e))?,
            bucket_kind,
            value: f[3]
                .trim()
                .parse()
                .map_err(|e| format!("Line {} bad value: {}", i + 1, e))?,
            credited_rate_annual: parse_opt_f64(f[4]),
            segment_id: parse_opt_str(f[5]),
            deposit_value: parse_opt_f64(f[6]),
            deposit_month: parse_opt_u32(f[7]),
            term_months: parse_opt_u32(f[8]),
            cap: parse_opt_f64(f[9]),
            par_rate: parse_opt_f64(f[10]),
            floor: parse_opt_f64(f[11]),
            index_id: parse_opt_str(f[12]),
            settled: parse_opt_bool(f[13]),
            // Optional 15th column (asset_class) — only for SeparateAccount;
            // absent in the existing 14-column extracts (back-compat).
            asset_class: f.get(14).and_then(|s| parse_opt_str(s)),
        });
    }
    Ok(buckets)
}

// ============================================================================
// InforceBucket → BucketedAccountValue conversion
// ============================================================================

use super::fund_bucket::{
    BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, EligibleValueMethod,
    FixedHoldingBucket, IndexSegmentBucket, IndexSegmentConfig, NewMoneyRateBucket,
};

/// Build a `BucketedAccountValue` from a slice of `InforceBucket` records
/// belonging to a single policy.
///
/// Both `FixedHolding` and `FixedAccount` kinds map to `BucketVariant::FixedHolding`
/// (the engine treats them identically — the distinction is informational for the
/// inforce extract).
///
/// The `charge_strategy` and optional `segment_config` come from the product TOML
/// (structural parameters, not policy data).
///
/// Validates required per-kind fields and numeric invariants (matching
/// `InforceData::validate`) rather than silently substituting fabricated
/// defaults when a bucket record is incomplete.
pub fn build_bucketed_av(
    buckets: &[InforceBucket],
    charge_strategy: ChargeDeductionStrategy,
    segment_config: Option<IndexSegmentConfig>,
) -> ActuarialResult<BucketedAccountValue> {
    fn req<T>(b: &InforceBucket, field: &str, opt: Option<T>) -> ActuarialResult<T> {
        opt.ok_or_else(|| {
            ActuarialError::Validation(format!(
                "Policy {} bucket seq {}: {} requires {field}",
                b.policy_id, b.bucket_seq, b.bucket_kind
            ))
        })
    }
    fn req_nonempty(
        b: &InforceBucket,
        field: &str,
        opt: &Option<String>,
    ) -> ActuarialResult<String> {
        req(b, field, opt.as_deref().filter(|s| !s.trim().is_empty())).map(str::to_string)
    }
    fn finite(b: &InforceBucket, field: &str, val: f64) -> ActuarialResult<f64> {
        if val.is_finite() {
            Ok(val)
        } else {
            Err(ActuarialError::Validation(format!(
                "Policy {} bucket seq {}: non-finite {field} ({val})",
                b.policy_id, b.bucket_seq
            )))
        }
    }

    let mut av = BucketedAccountValue::new(charge_strategy);
    av.segment_config = segment_config;

    for b in buckets {
        finite(b, "value", b.value)?;
        let variant = match b.bucket_kind {
            // SeparateAccount is a VUL holding, not a BucketedAccountValue bucket
            // — it seeds the single VUL account value + allocation via
            // `separate_account_allocation`, handled by the ALM, not here.
            InforceBucketKind::SeparateAccount => continue,
            InforceBucketKind::FixedHolding | InforceBucketKind::FixedAccount => {
                let rate = finite(
                    b,
                    "credited_rate_annual",
                    req(b, "credited_rate_annual", b.credited_rate_annual)?,
                )?;
                BucketVariant::FixedHolding(FixedHoldingBucket {
                    value: b.value,
                    credited_rate_annual: rate,
                })
            }
            InforceBucketKind::NewMoneyRate => {
                let rate = finite(
                    b,
                    "credited_rate_annual",
                    req(b, "credited_rate_annual", b.credited_rate_annual)?,
                )?;
                let deposit_month = req(b, "deposit_month", b.deposit_month)?;
                let guarantee_months = req(b, "term_months", b.term_months)?;
                if guarantee_months == 0 {
                    return Err(ActuarialError::Validation(format!(
                        "Policy {} bucket seq {}: NewMoneyRate term_months must be > 0",
                        b.policy_id, b.bucket_seq
                    )));
                }
                BucketVariant::NewMoneyRate(NewMoneyRateBucket {
                    value: b.value,
                    credited_rate_annual: rate,
                    deposit_month,
                    guarantee_months,
                    expiration_month: deposit_month + guarantee_months,
                    rolled: false,
                })
            }
            InforceBucketKind::IndexSegment => {
                let segment_id = req_nonempty(b, "segment_id", &b.segment_id)?;
                let deposit_value = finite(
                    b,
                    "deposit_value",
                    req(b, "deposit_value", b.deposit_value)?,
                )?;
                let deposit_month = req(b, "deposit_month", b.deposit_month)?;
                let term_months = req(b, "term_months", b.term_months)?;
                let cap = finite(b, "cap", req(b, "cap", b.cap)?)?;
                let par_rate = finite(b, "par_rate", req(b, "par_rate", b.par_rate)?)?;
                let floor = finite(b, "floor", req(b, "floor", b.floor)?)?;
                let index_id = req_nonempty(b, "index_id", &b.index_id)?;
                let settled = req(b, "settled", b.settled)?;
                if term_months == 0 || floor > cap || par_rate < 0.0 {
                    return Err(ActuarialError::Validation(format!(
                        "Policy {} bucket seq {}: invalid IndexSegment bounds \
                         (term_months={term_months}, floor={floor}, cap={cap}, par_rate={par_rate})",
                        b.policy_id, b.bucket_seq
                    )));
                }
                BucketVariant::IndexSegment(IndexSegmentBucket {
                    segment_id,
                    deposit_value,
                    current_value: b.value,
                    deposit_month,
                    term_months,
                    maturity_month: deposit_month + term_months,
                    cap,
                    par_rate,
                    floor,
                    index_id,
                    settled,
                    eligible_value_method: EligibleValueMethod::default(),
                    monthly_readings: Vec::new(),
                })
            }
        };
        av.add_bucket(variant);
    }

    Ok(av)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_policy(id: u64, product: &str) -> InforcePolicy {
        InforcePolicy {
            policy_id: id,
            product_id: product.into(),
            issue_age: 35,
            gender: "M".into(),
            risk_class: "NS".into(),
            face_amount: 500_000.0,
            annual_premium: 5_000.0,
            premium_mode: 1,
            issue_date: "2020-01-01".into(),
        }
    }

    #[test]
    fn valid_ul_dataset() {
        let policies = vec![sample_policy(1, "ul_standard")];
        let buckets = vec![InforceBucket::fixed_account(1, 1, 25_000.0, 0.04)];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(report.is_ok(), "{}", report);
        assert_eq!(report.error_count(), 0);
        assert_eq!(report.warning_count(), 0);
    }

    #[test]
    fn valid_iul_dataset() {
        let policies = vec![sample_policy(1, "iul_accumulation")];
        let buckets = vec![
            InforceBucket::fixed_holding(1, 1, 5_000.0, 0.025),
            InforceBucket::fixed_account(1, 2, 10_000.0, 0.04),
            InforceBucket::index_segment(
                1, 3, "1_SEG01", 8_000.0, 8_000.0, 12, 12, 0.10, 1.0, 0.0, "SP500", false,
            ),
        ];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(report.is_ok(), "{}", report);
    }

    #[test]
    fn duplicate_policy_id() {
        let policies = vec![
            sample_policy(1, "ul_standard"),
            sample_policy(1, "ul_standard"),
        ];
        let buckets = vec![InforceBucket::fixed_account(1, 1, 25_000.0, 0.04)];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(!report.is_ok());
        assert_eq!(report.error_count(), 1);
        assert!(report.errors()[0].message.contains("Duplicate policy_id"));
    }

    #[test]
    fn orphan_bucket() {
        let policies = vec![sample_policy(1, "ul_standard")];
        let buckets = vec![
            InforceBucket::fixed_account(1, 1, 25_000.0, 0.04),
            InforceBucket::fixed_account(999, 1, 10_000.0, 0.04), // no policy 999
        ];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(!report.is_ok());
        assert!(
            report.errors()[0]
                .message
                .contains("non-existent policy_id")
        );
    }

    #[test]
    fn duplicate_bucket_seq() {
        let policies = vec![sample_policy(1, "ul_standard")];
        let buckets = vec![
            InforceBucket::fixed_account(1, 1, 25_000.0, 0.04),
            InforceBucket::fixed_account(1, 1, 10_000.0, 0.035), // duplicate seq
        ];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(!report.is_ok());
        assert!(report.errors()[0].message.contains("Duplicate bucket_seq"));
    }

    #[test]
    fn missing_index_segment_fields() {
        let policies = vec![sample_policy(1, "iul_accumulation")];
        let buckets = vec![InforceBucket {
            policy_id: 1,
            bucket_seq: 1,
            bucket_kind: InforceBucketKind::IndexSegment,
            value: 10_000.0,
            credited_rate_annual: None,
            segment_id: Some("1_SEG01".into()),
            deposit_value: Some(10_000.0),
            deposit_month: None, // missing
            term_months: None,   // missing
            cap: Some(0.10),
            par_rate: Some(1.0),
            floor: Some(0.0),
            index_id: Some("SP500".into()),
            settled: Some(false),
            asset_class: None,
        }];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(!report.is_ok());
        let err = &report.errors()[0];
        assert!(err.message.contains("deposit_month"));
        assert!(err.message.contains("term_months"));
    }

    #[test]
    fn missing_fixed_credited_rate() {
        let policies = vec![sample_policy(1, "ul_standard")];
        let buckets = vec![InforceBucket {
            policy_id: 1,
            bucket_seq: 1,
            bucket_kind: InforceBucketKind::FixedAccount,
            value: 25_000.0,
            credited_rate_annual: None, // missing
            segment_id: None,
            deposit_value: None,
            deposit_month: None,
            term_months: None,
            cap: None,
            par_rate: None,
            floor: None,
            index_id: None,
            settled: None,
            asset_class: None,
        }];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(!report.is_ok());
        assert!(report.errors()[0].message.contains("credited_rate_annual"));
    }

    #[test]
    fn floor_exceeds_cap() {
        let policies = vec![sample_policy(1, "iul_accumulation")];
        let buckets = vec![InforceBucket::index_segment(
            1, 1, "1_SEG01", 8_000.0, 8_000.0, 12, 12, 0.05, 1.0, 0.10, // floor > cap
            "SP500", false,
        )];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(!report.is_ok());
        assert!(report.errors()[0].message.contains("floor"));
        assert!(report.errors()[0].message.contains("exceeds cap"));
    }

    #[test]
    fn invalid_face_amount() {
        let mut policy = sample_policy(1, "ul_standard");
        policy.face_amount = -100_000.0;
        let data = InforceData::new(vec![policy], vec![]);
        let report = data.validate();
        assert!(!report.is_ok());
        assert!(report.errors()[0].message.contains("face_amount"));
    }

    #[test]
    fn unusual_premium_mode_warns() {
        let mut policy = sample_policy(1, "ul_standard");
        policy.premium_mode = 6; // bi-monthly? not standard
        let buckets = vec![InforceBucket::fixed_account(1, 1, 25_000.0, 0.04)];
        let data = InforceData::new(vec![policy], buckets);
        let report = data.validate();
        assert!(report.is_ok()); // warnings don't fail
        assert_eq!(report.warning_count(), 1);
        assert!(report.warnings()[0].message.contains("premium_mode"));
    }

    #[test]
    fn negative_bucket_value_warns() {
        let policies = vec![sample_policy(1, "ul_standard")];
        let buckets = vec![InforceBucket::fixed_account(1, 1, -500.0, 0.04)];
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(report.is_ok()); // negative value is a warning, not error
        assert_eq!(report.warning_count(), 1);
    }

    #[test]
    fn empty_dataset_is_valid() {
        let data = InforceData::new(vec![], vec![]);
        let report = data.validate();
        assert!(report.is_ok());
        assert_eq!(report.policy_count, 0);
        assert_eq!(report.bucket_count, 0);
    }

    #[test]
    fn issue_age_over_120() {
        let mut policy = sample_policy(1, "ul_standard");
        policy.issue_age = 125;
        let data = InforceData::new(vec![policy], vec![]);
        let report = data.validate();
        assert!(!report.is_ok());
        assert!(report.errors()[0].message.contains("Issue age"));
    }

    #[test]
    fn report_display() {
        let policies = vec![
            sample_policy(1, "ul_standard"),
            sample_policy(1, "ul_standard"), // duplicate
        ];
        let data = InforceData::new(policies, vec![]);
        let report = data.validate();
        let display = format!("{}", report);
        assert!(display.contains("1 errors"));
        assert!(display.contains("Duplicate policy_id"));
    }

    // ── CSV loading tests ─────────────────────────────────────────

    fn write_synthetic_inforce_csvs() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("policies.csv"),
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
             1,ul_standard,45,M,PF,250000,2800,Monthly,2021-11-01\n\
             2,ul_standard,60,M,PF,1000000,15500,Monthly,2024-07-01\n\
             3,iul_accumulation,57,M,NS,750000,10900,Annual,2015-02-01\n\
             4,ul_standard,58,F,SM,750000,11200,Annual,2018-04-01\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("fund_buckets.csv"),
            "policy_id,bucket_seq,bucket_kind,value,credited_rate_annual,segment_id,deposit_value,deposit_month,term_months,cap,par_rate,floor,index_id,settled,asset_class\n\
             1,1,FixedAccount,8757.21,0.0376,,,,,,,,,\n\
             2,1,FixedAccount,8674.94,0.039,,,,,,,,,\n\
             3,1,FixedHolding,6747.57,0.0302,,,,,,,,,\n\
             3,2,FixedAccount,19370.29,0.0388,,,,,,,,,\n\
             3,3,IndexSegment,7929.52,,3_SEG01,7929.52,107,12,0.1001,1.0,0.0,SP500,false,\n\
             4,1,FixedAccount,15000.00,0.035,,,,,,,,,\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn load_policies_csv_from_data() {
        let tmp = write_synthetic_inforce_csvs();
        let path = tmp.path().join("policies.csv");
        let policies = load_policies_csv(&path).unwrap();
        assert!(policies.len() >= 3, "Expected at least 3 policies");
        // Check first policy
        assert_eq!(policies[0].policy_id, 1);
        assert_eq!(policies[0].product_id, "ul_standard");
        assert_eq!(policies[0].issue_age, 45);
        assert_eq!(policies[0].gender, "M");
        assert_eq!(policies[0].premium_mode, 12); // "Monthly"
    }

    #[test]
    fn load_buckets_csv_from_data() {
        let tmp = write_synthetic_inforce_csvs();
        let path = tmp.path().join("fund_buckets.csv");
        let buckets = load_buckets_csv(&path).unwrap();
        assert!(buckets.len() >= 3, "Expected multiple bucket records");
        // Check a known index segment (policy 3, seq 3)
        let seg = buckets
            .iter()
            .find(|b| b.policy_id == 3 && b.bucket_seq == 3)
            .unwrap();
        assert_eq!(seg.bucket_kind, InforceBucketKind::IndexSegment);
        assert!(seg.segment_id.as_deref() == Some("3_SEG01"));
        assert!(seg.cap.unwrap() > 0.0);
    }

    #[test]
    fn load_and_validate_inforce_data() {
        let tmp = write_synthetic_inforce_csvs();
        let pol_path = tmp.path().join("policies.csv");
        let bkt_path = tmp.path().join("fund_buckets.csv");
        let policies = load_policies_csv(&pol_path).unwrap();
        let buckets = load_buckets_csv(&bkt_path).unwrap();
        let data = InforceData::new(policies, buckets);
        let report = data.validate();
        assert!(report.is_ok(), "Validation failed:\n{}", report);
    }

    #[test]
    fn build_bucketed_av_from_inforce() {
        use crate::fund_bucket::{BucketVariant, ChargeDeductionStrategy};

        let buckets = vec![
            InforceBucket::fixed_holding(1, 1, 5_000.0, 0.025),
            InforceBucket::fixed_account(1, 2, 10_000.0, 0.04),
            InforceBucket::index_segment(
                1, 3, "1_SEG01", 8_000.0, 8_000.0, 12, 12, 0.10, 1.0, 0.0, "SP500", false,
            ),
        ];

        let av = build_bucketed_av(&buckets, ChargeDeductionStrategy::ProRata, None)
            .expect("valid inforce buckets");
        assert_eq!(av.total_value(), 23_000.0);
        let all = av.buckets();
        assert_eq!(all.len(), 3);
        assert_matches!(all[0], BucketVariant::FixedHolding(_));
        assert_matches!(all[1], BucketVariant::FixedHolding(_));
        assert_matches!(all[2], BucketVariant::IndexSegment(_));

        if let BucketVariant::IndexSegment(ref seg) = all[2] {
            assert_eq!(seg.segment_id, "1_SEG01");
            assert_eq!(seg.cap, 0.10);
            assert_eq!(seg.maturity_month, 24); // deposit_month 12 + term 12
        }
    }

    #[test]
    fn build_bucketed_av_plain_ul_single_fixed_account() {
        // T-311b: plain-UL inforce is represented as a single FixedAccount
        // bucket — the canonical opening-AV source (vs the new-business
        // monthly-premium placeholder). The inforce golden's
        // `1,1,FixedAccount,100,...` row lands a $100 opening AV.
        use crate::fund_bucket::{BucketVariant, ChargeDeductionStrategy};

        let buckets = vec![InforceBucket::fixed_account(1, 1, 100.0, 0.0)];
        let av = build_bucketed_av(&buckets, ChargeDeductionStrategy::ProRata, None)
            .expect("valid fixed account bucket");
        assert_eq!(av.total_value(), 100.0);
        let all = av.buckets();
        assert_eq!(all.len(), 1);
        assert_matches!(all[0], BucketVariant::FixedHolding(_));
    }

    #[test]
    fn separate_account_allocation_is_value_share() {
        // VA-1: a VUL policy's SeparateAccount buckets → total value + allocation
        // (value share per asset class), summing to 1.0.
        let buckets = vec![
            InforceBucket::separate_account(1, 1, 60_000.0, "Equity"),
            InforceBucket::separate_account(1, 2, 40_000.0, "FixedIncome"),
        ];
        let (total, alloc) = separate_account_allocation(&buckets).expect("VUL policy");
        assert_eq!(total, 100_000.0);
        assert!((alloc[&AssetClass::Equity] - 0.6).abs() < 1e-12);
        assert!((alloc[&AssetClass::FixedIncome] - 0.4).abs() < 1e-12);
        assert!((alloc.values().sum::<f64>() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn separate_account_allocation_none_for_non_vul() {
        // A plain-UL (FixedAccount) policy has no SeparateAccount buckets ⇒ None,
        // so the ALM leaves it on the standard single-rate path.
        let buckets = vec![InforceBucket::fixed_account(1, 1, 100.0, 0.04)];
        assert!(separate_account_allocation(&buckets).is_none());
    }

    #[test]
    fn separate_account_kind_round_trips_and_validates() {
        assert_eq!(
            InforceBucketKind::parse("SeparateAccount"),
            Some(InforceBucketKind::SeparateAccount)
        );
        assert_eq!(
            InforceBucketKind::SeparateAccount.to_string(),
            "SeparateAccount"
        );
        // A SeparateAccount with a bad asset_class is flagged by validation.
        let policies = vec![sample_policy(1, "vul_custom")];
        let mut bad = InforceBucket::separate_account(1, 1, 100.0, "Equity");
        bad.asset_class = Some("NotAClass".into());
        let report = InforceData::new(policies, vec![bad]).validate();
        assert!(
            report
                .errors()
                .iter()
                .any(|e| e.message.contains("asset_class"))
        );
    }

    #[test]
    fn build_bucketed_av_rejects_missing_required_fields_and_invalid_bounds() {
        use crate::fund_bucket::ChargeDeductionStrategy;

        // FixedAccount missing credited_rate_annual
        let mut fixed = InforceBucket::fixed_account(1, 1, 1_000.0, 0.04);
        fixed.credited_rate_annual = None;
        let err = build_bucketed_av(&[fixed], ChargeDeductionStrategy::ProRata, None)
            .expect_err("FixedAccount without credited_rate_annual must fail");
        assert_matches!(err, ActuarialError::Validation(_));

        // NewMoneyRate missing deposit_month / term_months == 0
        let nm = InforceBucket {
            policy_id: 1,
            bucket_seq: 1,
            bucket_kind: InforceBucketKind::NewMoneyRate,
            value: 1_000.0,
            credited_rate_annual: Some(0.05),
            segment_id: None,
            deposit_value: None,
            deposit_month: None,
            term_months: Some(12),
            cap: None,
            par_rate: None,
            floor: None,
            index_id: None,
            settled: None,
            asset_class: None,
        };
        assert_matches!(
            build_bucketed_av(&[nm], ChargeDeductionStrategy::ProRata, None).unwrap_err(),
            ActuarialError::Validation(_)
        );
        let nm_zero_term = InforceBucket {
            policy_id: 1,
            bucket_seq: 1,
            bucket_kind: InforceBucketKind::NewMoneyRate,
            value: 1_000.0,
            credited_rate_annual: Some(0.05),
            segment_id: None,
            deposit_value: None,
            deposit_month: Some(1),
            term_months: Some(0),
            cap: None,
            par_rate: None,
            floor: None,
            index_id: None,
            settled: None,
            asset_class: None,
        };
        assert_matches!(
            build_bucketed_av(&[nm_zero_term], ChargeDeductionStrategy::ProRata, None).unwrap_err(),
            ActuarialError::Validation(_)
        );

        // IndexSegment missing cap, empty index_id, floor > cap, and NaN value
        let mut seg_no_cap = InforceBucket::index_segment(
            1, 1, "S1", 1_000.0, 1_000.0, 1, 12, 0.10, 1.0, 0.0, "SP500", false,
        );
        seg_no_cap.cap = None;
        assert_matches!(
            build_bucketed_av(&[seg_no_cap], ChargeDeductionStrategy::ProRata, None).unwrap_err(),
            ActuarialError::Validation(_)
        );

        let seg_empty_idx = InforceBucket::index_segment(
            1, 1, "S1", 1_000.0, 1_000.0, 1, 12, 0.10, 1.0, 0.0, "   ", false,
        );
        assert_matches!(
            build_bucketed_av(&[seg_empty_idx], ChargeDeductionStrategy::ProRata, None)
                .unwrap_err(),
            ActuarialError::Validation(_)
        );

        let seg_bad_bounds = InforceBucket::index_segment(
            1, 1, "S1", 1_000.0, 1_000.0, 1, 12, 0.02, 1.0, 0.05, "SP500", false,
        );
        assert_matches!(
            build_bucketed_av(&[seg_bad_bounds], ChargeDeductionStrategy::ProRata, None)
                .unwrap_err(),
            ActuarialError::Validation(_)
        );

        let bad_val = InforceBucket::fixed_account(1, 1, f64::NAN, 0.04);
        assert_matches!(
            build_bucketed_av(&[bad_val], ChargeDeductionStrategy::ProRata, None).unwrap_err(),
            ActuarialError::Validation(_)
        );
    }

    #[test]
    fn buckets_by_policy_groups_all_buckets_in_single_pass() {
        let data = InforceData::new(
            vec![sample_policy(1, "ul"), sample_policy(2, "ul")],
            vec![
                InforceBucket::fixed_account(1, 1, 1_000.0, 0.04),
                InforceBucket::fixed_account(2, 1, 2_000.0, 0.04),
                InforceBucket::fixed_account(1, 2, 500.0, 0.03),
            ],
        );
        let grouped = data.buckets_by_policy();
        assert_eq!(grouped[&1].len(), 2);
        assert_eq!(grouped[&2].len(), 1);
        assert_eq!(grouped[&1].len(), data.buckets_for_policy(1).len());
        assert_eq!(grouped[&2].len(), data.buckets_for_policy(2).len());
    }
}
