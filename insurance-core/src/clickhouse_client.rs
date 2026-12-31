use crate::database::env_password_or_dev_fallback;
use crate::{InsuranceCoreError, ProjectionRun};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use clickhouse::{Client, Row};
use flexible_engine::breakdown::ReserveBreakdown;
use flexible_engine::nlg::CgBucketPeriodDetail;
use flexible_engine::output::MonthlyPeriod;
use serde::{Deserialize, Serialize};
use std::env;
use uuid::Uuid;

/// A denormalized projection transaction row for the ClickHouse `projection_transactions` table.
///
/// Each row represents a single journal entry line (debit or credit) with the transaction
/// header fields inlined. The `debit` and `credit` fields are `i128` values representing
/// `Decimal128(4)` — i.e., the value multiplied by 10,000. For example, `1000.0000` is
/// stored as `10_000_000_i128`.
#[derive(Debug, Clone, Row, Serialize, Deserialize)]
pub struct ClickhouseTransaction {
    #[serde(with = "clickhouse::serde::uuid")]
    pub transaction_id: Uuid,
    #[serde(with = "clickhouse::serde::uuid")]
    pub projection_run_id: Uuid,
    #[serde(with = "clickhouse::serde::uuid")]
    pub policy_id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::date")]
    pub projection_date: NaiveDate,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    pub transaction_timestamp: DateTime<Utc>,
    pub source: String,
    pub description: Option<String>,
    pub account_code: String,
    pub account_type: i8, // Enum8: Asset=1, Liability=2, Equity=3, Revenue=4, Expense=5
    pub debit: i128,      // Decimal128(4): value * 10_000
    pub credit: i128,     // Decimal128(4): value * 10_000
    pub entry_description: Option<String>,
    /// What produced this entry — `alm_block`, `policy`, `block_adjustment`,
    /// `asset_model`, and so on. Empty on a row written before the column
    /// existed.
    pub emitter_kind: String,
    /// Which one: a block id, a policy id, a category name.
    ///
    /// `LowCardinality` on `emitter_kind` and not here, because the kinds are a
    /// closed set and the ids are not — a per-policy run has one id per policy.
    pub emitter_id: String,
    /// The sub-account dimension: `R4040` + `"coi"` reads as `R4040-001`-style
    /// detail. A TAG, not an account code — no chart row, no foreign key.
    ///
    /// `LowCardinality` because the vocabulary is small and authored.
    pub sub_account: String,
    pub policy_number: String,
    pub product_type: String,
    pub projection_month: u32,
}

impl ClickhouseTransaction {
    // Enum8 values matching the ClickHouse schema
    pub const ACCOUNT_TYPE_ASSET: i8 = 1;
    pub const ACCOUNT_TYPE_LIABILITY: i8 = 2;
    pub const ACCOUNT_TYPE_EQUITY: i8 = 3;
    pub const ACCOUNT_TYPE_REVENUE: i8 = 4;
    pub const ACCOUNT_TYPE_EXPENSE: i8 = 5;

    /// Convert an account type string to the Enum8 i8 value.
    /// Returns `None` for unrecognized types.
    pub fn account_type_from_str(s: &str) -> Option<i8> {
        match s {
            "Asset" => Some(Self::ACCOUNT_TYPE_ASSET),
            "Liability" => Some(Self::ACCOUNT_TYPE_LIABILITY),
            "Equity" => Some(Self::ACCOUNT_TYPE_EQUITY),
            "Revenue" => Some(Self::ACCOUNT_TYPE_REVENUE),
            "Expense" => Some(Self::ACCOUNT_TYPE_EXPENSE),
            _ => None,
        }
    }

    /// Maximum magnitude representable in ClickHouse `Decimal128(4)` (`10^38 - 1`).
    pub const MAX_DECIMAL128_SCALED: i128 = 10_i128.pow(38) - 1;

    /// Convert a floating-point amount to the Decimal128(4) i128 representation,
    /// rounding half-away-from-zero at the 4th decimal (`f64::round` semantics).
    /// The previous `as i128` truncation toward zero biased every stored amount
    /// downward by up to 1e-4 (spec/numerical-hardening/ REQ-203).
    ///
    /// Returns `None` if `value` is non-finite (`NaN`, `±Inf`) or if scaling by
    /// `10_000` overflows ClickHouse `Decimal128(4)` (`|scaled| >= 10^38`).
    pub fn decimal128_from_f64(value: f64) -> Option<i128> {
        if !value.is_finite() {
            return None;
        }
        let scaled = (value * 10_000.0).round();
        if !scaled.is_finite() || scaled.abs() >= 1e38 {
            return None;
        }
        let int = scaled as i128;
        (int.unsigned_abs() <= Self::MAX_DECIMAL128_SCALED as u128).then_some(int)
    }
}

/// A policy state snapshot row for ClickHouse `policy_snapshots` table.
#[derive(Debug, Clone, Row, Serialize, Deserialize)]
pub struct ClickhouseSnapshot {
    #[serde(with = "clickhouse::serde::uuid")]
    pub projection_run_id: uuid::Uuid,
    pub policy_id: String,
    pub policy_month: u32,
    pub account_value: f64,
    pub cumulative_premiums: f64,
    pub tax_basis: f64,
    pub death_benefit: f64,
    pub surrender_value: f64,
    pub inforce: f64,
    pub loan_balance: f64,
    pub loaned_av: f64,
    pub nlg_active: u8,
    pub nlg_ever_failed: u8,
    pub nlg_accumulated_value: f64,
    pub tax_7702_qualifies: u8,
    pub tax_7702_cumulative_glp: f64,
    pub bucket_values: String,
    pub snapshot_json: String,
    pub attained_age_months: u32,
}

/// A direction-change event row for ClickHouse `direction_changes` table.
///
/// Mirrors `migrations/clickhouse/03_direction_changes.sql`. Built from
/// `(run_id, &DirectionChange)` via [`ClickhouseDirectionChange::from_change`].
/// The hybrid schema layout — typed common columns + JSON `extras` — lets
/// future variants land without a column migration; the per-variant `extras`
/// shape is documented in the SQL file and in `from_change`.
#[derive(Debug, Clone, Row, Serialize, Deserialize)]
pub struct ClickhouseDirectionChange {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: uuid::Uuid,
    pub block_id: String,
    pub month: u32,
    pub kind: String,
    pub detail: String,
    pub percentage_change: f64,
    pub prev_value: Option<f64>,
    pub new_value: Option<f64>,
    pub category: Option<String>,
    /// Variant-specific overflow as a JSON object string. `"{}"` when the
    /// variant has nothing variant-specific to record. Per-`kind` shape lives
    /// in [`ClickhouseDirectionChange::from_change`] and the migration's
    /// header comment.
    pub extras: String,
}

impl ClickhouseDirectionChange {
    /// Convert a runtime `DirectionChange` into the persistence row.
    ///
    /// Per-variant mapping (kept in sync with the migration's header comment):
    ///
    /// | variant              | category    | prev_value | new_value | extras                                              |
    /// |----------------------|-------------|------------|-----------|-----------------------------------------------------|
    /// | reserve_jump         | basis_name  | expected   | actual    | `{}`                                                |
    /// | av_collapse          | NULL        | prev_av    | new_av    | `{}`                                                |
    /// | earned_rate_swing    | NULL        | prev_rate  | new_rate  | `{}`                                                |
    /// | premium_shift        | NULL        | prev_prem  | new_prem  | `{}`                                                |
    /// | assumption_fallback  | policy_id   | NULL       | NULL      | `{"original": str, "fallback": str, "reason": str}` |
    pub fn from_change(run_id: uuid::Uuid, change: &crate::alm::DirectionChange) -> Self {
        use crate::alm::DirectionChange;
        let kind = change.kind().to_string();
        let block_id = change.block_id().to_string();
        let month = change.month();
        let detail = change.detail();
        let percentage_change = change.percentage_change();

        let (prev_value, new_value, category, extras) = match change {
            DirectionChange::UnexpectedReserveJump {
                basis_name,
                expected,
                actual,
                ..
            } => (
                Some(*expected),
                Some(*actual),
                Some(basis_name.clone()),
                "{}".to_string(),
            ),
            DirectionChange::AccountValueCollapse {
                prev_av, new_av, ..
            } => (Some(*prev_av), Some(*new_av), None, "{}".to_string()),
            DirectionChange::EarnedRateSwing {
                prev_rate,
                new_rate,
                ..
            } => (Some(*prev_rate), Some(*new_rate), None, "{}".to_string()),
            DirectionChange::MassivePremiumShift {
                prev_premium,
                new_premium,
                ..
            } => (
                Some(*prev_premium),
                Some(*new_premium),
                None,
                "{}".to_string(),
            ),
            DirectionChange::AssumptionFallbackTriggered {
                policy_id,
                original,
                fallback,
                reason,
                ..
            } => {
                let extras = serde_json::json!({
                    "original": original,
                    "fallback": fallback,
                    "reason": reason,
                })
                .to_string();
                (None, None, Some(policy_id.clone()), extras)
            }
        };

        Self {
            run_id,
            block_id,
            month,
            kind,
            detail,
            percentage_change,
            prev_value,
            new_value,
            category,
            extras,
        }
    }
}

/// A block-aggregated row of per-policy diagnostics destined for the
/// ClickHouse `block_diagnostic_counts` table (migration 04).
///
/// Per-policy diagnostics fire at `(policy_id, month)` granularity which
/// is too high-cardinality for cross-run pattern fingerprinting — the
/// exact `policy_id × month` pair is mostly unique per run, so the same
/// natural key wouldn't recur. We aggregate to `(block_id, month,
/// category)` before persisting, which keeps the natural key coarse
/// enough to recur (same shape that makes direction-change pattern
/// fingerprinting work).
///
/// `severity` carries the *highest* severity seen across the rolled-up
/// diagnostics; `count` is the number of distinct diagnostics rolled
/// in; `sample_policy_ids` carries up to `MAX_SAMPLE_POLICY_IDS` policy
/// ids comma-separated for the in-run drill-down (audit / inspection).
#[derive(Debug, Clone, Row, Serialize, Deserialize)]
pub struct ClickhouseBlockDiagnosticCount {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: uuid::Uuid,
    pub block_id: String,
    pub month: u32,
    pub category: String,
    pub severity: String,
    pub count: u32,
    pub sample_policy_ids: String,
}

const MAX_SAMPLE_POLICY_IDS: usize = 5;

impl ClickhouseBlockDiagnosticCount {
    /// Filter + roll up a slice of `Diagnostic`s into block-aggregated
    /// rows for ClickHouse persistence.
    ///
    /// Filtering: only diagnostics whose `category` is in
    /// `persistable_category()` are included; everything else is
    /// ignored (run-level / startup-only categories don't fit the
    /// `(block, month, category)` natural key).
    ///
    /// Aggregation key: `(block_id, month, category)`. Diagnostics
    /// whose context lacks `block_id` or `month` are skipped (no key
    /// to aggregate under). Within each group:
    ///
    ///   - `count` = number of diagnostics
    ///   - `severity` = highest severity seen (Critical > Error > Warning > Info)
    ///   - `sample_policy_ids` = up to `MAX_SAMPLE_POLICY_IDS` of the
    ///     diagnostics' policy_ids, comma-joined, in insertion order
    ///     (deduplicated)
    ///
    /// Returns rows ordered by `(block_id, month, category)` for
    /// deterministic test output.
    pub fn aggregate(
        run_id: uuid::Uuid,
        diagnostics: &[crate::diagnostics::Diagnostic],
    ) -> Vec<Self> {
        Self::aggregate_with_monthly(run_id, diagnostics, &std::collections::BTreeMap::new())
    }

    /// Merge full `diagnostics` with compact per-month buckets (used for
    /// deduplicated `NlgFailure` and `Tax7702Violation` categories, `#781`) so
    /// ClickHouse `block_diagnostic_counts` preserves exact monthly totals.
    pub fn aggregate_with_monthly(
        run_id: uuid::Uuid,
        diagnostics: &[crate::diagnostics::Diagnostic],
        monthly_counts: &crate::diagnostics::MonthlyDiagnosticCounts,
    ) -> Vec<Self> {
        use std::collections::BTreeMap;

        struct Acc {
            severity: crate::diagnostics::Severity,
            count: u32,
            samples: Vec<String>,
        }
        let mut acc: BTreeMap<(String, u32, &'static str), Acc> = BTreeMap::new();

        for d in diagnostics {
            if !persistable_category(d.category) {
                continue;
            }
            let Some(block_id) = d.context.block_id.as_deref() else {
                continue;
            };
            let Some(month) = d.context.month else {
                continue;
            };
            if matches!(
                d.category,
                crate::diagnostics::DiagnosticCategory::NlgFailure
                    | crate::diagnostics::DiagnosticCategory::Tax7702Violation
            ) && monthly_counts.contains_key(&(block_id.to_string(), month, d.category))
            {
                continue;
            }
            let key = (block_id.to_string(), month, d.category.as_str());
            let entry = acc.entry(key).or_insert_with(|| Acc {
                severity: d.severity,
                count: 0,
                samples: Vec::new(),
            });
            entry.count += 1;
            if d.severity > entry.severity {
                entry.severity = d.severity;
            }
            if let Some(pid) = d.context.policy_id.as_deref()
                && entry.samples.len() < MAX_SAMPLE_POLICY_IDS
                && !entry.samples.iter().any(|s| s == pid)
            {
                entry.samples.push(pid.to_string());
            }
        }

        for ((block_id, month, cat), bucket) in monthly_counts {
            if !persistable_category(*cat) {
                continue;
            }
            let key = (block_id.clone(), *month, cat.as_str());
            let entry = acc.entry(key).or_insert_with(|| Acc {
                severity: bucket.severity,
                count: 0,
                samples: Vec::new(),
            });
            entry.count = entry
                .count
                .saturating_add(u32::try_from(bucket.count).unwrap_or(u32::MAX));
            if bucket.severity > entry.severity {
                entry.severity = bucket.severity;
            }
            for pid in &bucket.sample_policy_ids {
                if entry.samples.len() >= MAX_SAMPLE_POLICY_IDS {
                    break;
                }
                if !entry.samples.contains(pid) {
                    entry.samples.push(pid.clone());
                }
            }
        }

        acc.into_iter()
            .map(
                |((block_id, month, category), entry)| ClickhouseBlockDiagnosticCount {
                    run_id,
                    block_id,
                    month,
                    category: category.to_string(),
                    severity: entry.severity.as_str().to_string(),
                    count: entry.count,
                    sample_policy_ids: entry.samples.join(","),
                },
            )
            .collect()
    }
}

/// Exhaustive classifier deciding which `DiagnosticCategory` variants persist to
/// `block_diagnostic_counts`. Every block/policy-month degradation, fallback,
/// shortfall, or assumption-gap category is persisted (`true`). Categories that
/// fire run- or startup-level (no `(block, month)` context), informational
/// duration telemetry, or categories with their own dedicated tables/surfaces
/// (`DirectionChange`, `ForcedSale`, `DynamicAllocationApplied`) are explicitly
/// excluded (`false`). No wildcard arm is used so new categories require an
/// explicit decision at compile time.
fn persistable_category(category: crate::diagnostics::DiagnosticCategory) -> bool {
    use crate::diagnostics::DiagnosticCategory;
    match category {
        DiagnosticCategory::NegativeAccountValue
        | DiagnosticCategory::ReserveCalculationFailed
        | DiagnosticCategory::PolicyStepFailed
        | DiagnosticCategory::UnexpectedCalculationResult
        | DiagnosticCategory::AssumptionOutOfRange
        | DiagnosticCategory::ProjectionTruncated
        | DiagnosticCategory::NlgFailure
        | DiagnosticCategory::Tax7702Violation
        | DiagnosticCategory::KernelFallback
        | DiagnosticCategory::LiquidationShortfall
        | DiagnosticCategory::AssumptionsMissing
        | DiagnosticCategory::PolicyLeftTheBooks
        | DiagnosticCategory::CreditedRateStrategyMissing
        | DiagnosticCategory::AssetModelMissing
        | DiagnosticCategory::EffectiveDurationSkipped
        | DiagnosticCategory::UnmappedCashFlowCategory
        | DiagnosticCategory::LapsePreventionCapBinding
        | DiagnosticCategory::EndowmentNotAchievable
        | DiagnosticCategory::AdminValueMismatch
        | DiagnosticCategory::KrdReinvestmentFallback
        | DiagnosticCategory::KrdReinvestmentDiscountOnlyVa
        | DiagnosticCategory::HedgeFallback
        | DiagnosticCategory::ReinsuranceWarning
        | DiagnosticCategory::LapseTableTailCarryForward => true,
        DiagnosticCategory::DirectionChange
        | DiagnosticCategory::ValidationFailed
        | DiagnosticCategory::ThresholdExceeded
        | DiagnosticCategory::PhnyReviewThreshold
        | DiagnosticCategory::MissingInnerLoopConfig
        | DiagnosticCategory::MissingProductKey
        | DiagnosticCategory::ForcedSale
        | DiagnosticCategory::DynamicAllocationApplied
        | DiagnosticCategory::StochasticDurationResolved
        | DiagnosticCategory::ParShiftEffectiveDurationResolved
        | DiagnosticCategory::KeyRateDurationsResolved
        | DiagnosticCategory::DurationGapsResolved
        | DiagnosticCategory::KrdReinvestmentOptimized
        | DiagnosticCategory::KrdReinvestmentSummary
        | DiagnosticCategory::HedgeRebalanced
        | DiagnosticCategory::HedgeSummary
        | DiagnosticCategory::ReinsuranceApplied
        | DiagnosticCategory::UnsupportedAssumption => false,
    }
}

// ── Tracestore row structs (Slice 1) ─────────────────────────────────────────

/// A per-policy per-month flat MonthlyPeriod row for ClickHouse
/// `policy_monthly_period` table (migration 05).
///
/// Maps 1-to-1 with the non-nested fields of `MonthlyPeriod` in
/// `actuarial-math/src/flexible/output.rs`. Excluded per design.md §2.1:
/// `reserves`, `bucket_detail`, `cg_detail`, `shadow_account_values`, `snapshot`.
///
/// Built via [`ClickhouseMonthlyPeriod::from_monthly_period`] which takes the
/// run context (`run_id`, `policy_id`, `block_id`) as extra parameters rather
/// than storing them on `MonthlyPeriod` itself — preserving the hot-path
/// allocation discipline.
#[derive(Debug, Clone, Row, Serialize, Deserialize, PartialEq)]
pub struct ClickhouseMonthlyPeriod {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: Uuid,
    pub policy_id: String,
    pub block_id: String,
    pub month: u32,

    // Account-value flow (dollars)
    pub bom_account_value: f64,
    pub bom_inforce: f64,
    pub premium: f64,
    pub coi_charge: f64,
    /// Uncollectable charges (migration 31): assessed less collected this
    /// month, the pot outstanding, and the part of it a premium collected.
    pub coi_charge_shortfall: f64,
    pub expense_charges: f64,
    pub expense_charges_shortfall: f64,
    pub uncollectable_charges: f64,
    pub uncollectable_charges_collected: f64,
    /// The rider fees, charged on a benefit base rather than on the account
    /// value, and so not part of `expense_charges` (spec/glwb-rider FR-7).
    pub gmdb_fee: f64,
    pub glwb_fee: f64,
    /// The insurer's payment under a living-benefit rider once the account
    /// value is gone. Recorded nowhere else: there is no charge, no withdrawal
    /// and no account-value movement to see it in.
    pub glwb_payment: f64,
    pub gmab_fee: f64,
    pub gmmb_fee: f64,
    pub gmib_fee: f64,
    pub gmab_topup: f64,
    pub gmib_payment: f64,
    pub interest_credited: f64,
    pub death_benefit: f64,
    pub death_claims: f64,
    pub surrender_value: f64,
    pub surrender_benefits: f64,
    pub eom_account_value: f64,
    pub eom_inforce: f64,

    // Rates and decrements (decimal fractions)
    pub mortality_rate: f64,
    pub lapse_rate: f64,
    pub av_released_at_death: f64,
    pub av_released_at_lapse: f64,
    pub av_released_at_maturity: f64,
    pub present_value: f64,

    // NLG (0/1)
    pub nlg_active: u8,

    // Loan
    pub loan_balance: f64,
    pub loan_interest: f64,
    pub overloan: u8,

    // Maturity / withdrawal
    pub maturity_benefit: f64,
    pub withdrawal_amount: f64,
    pub withdrawal_surrender_charge: f64,
    pub withdrawal_fee: f64,

    // 7702 tax compliance
    pub tax_7702_qualifies: u8,
    pub tax_7702_limit: f64,
    pub tax_7702_actual: f64,
    pub tax_7702_excess: f64,
    pub premium_refund: f64,
    pub cvat_db_increase: f64,
    /// Additional gross premium applied above stated premium to prevent lapse
    /// this month (backward-walk linear solve). Zero when the feature is off
    /// or no top-up was needed. Populated from `MonthlyPeriod.lapse_prevention_top_up`.
    pub lapse_prevention_top_up: f64,

    // ── Migration 20: the four fields nothing stored ──────────────────────
    /// Projected company expense the company defers under GAAP, **per policy**.
    /// The block-level accumulation is `block_liability_monthly`; what was
    /// missing here is the attribution — which policy incurred it — and that is
    /// the prerequisite for answering the DAC question per policy.
    pub acquisition_expense: f64,
    /// Projected company expense that is a period cost on both bases, per policy.
    pub maintenance_expense: f64,
    /// The **uncapped** lapse-prevention shortfall. When the cap binds this
    /// exceeds `lapse_prevention_top_up`, and the difference is the shortfall
    /// not made up — invisible with only the applied amount stored.
    pub lapse_prevention_gap: f64,
    /// Fraction of scheduled premium suspended: 0.0 paying, 1.0 suspended.
    /// Without it a reduced premium is indistinguishable from a policy that
    /// simply pays less.
    pub premium_suspended_share: f64,

    // ── Migration 21 ──────────────────────────────────────────────────────
    /// Projected company expense per category. `Map(String, Float64)` so the
    /// category list stays in data — a column each would demand a migration
    /// every time an actuary names a new category. Empty for assumptions
    /// authored as expense rows.
    pub expenses_by_category: std::collections::BTreeMap<String, f64>,

    // ── Migration 23 ──────────────────────────────────────────────────────
    /// Commission per category. Empty on any run before 2026-09-13, when
    /// commissions were schema-only — which is NOT the same as a policy having
    /// paid none.
    pub commissions_by_category: std::collections::BTreeMap<String, f64>,

    // ── Migration 32: ISWL (spec/iswl REQ-306) ────────────────────────────
    /// The part of `premium` an ISWL fund paid under the premium offset,
    /// pool-level. Zero for every other product.
    pub premium_from_fund: f64,
    /// ISWL's guaranteed cash value per policy in force. Zero otherwise.
    pub guaranteed_cash_value: f64,

    // ── Migration 33: ISWL fund ledger legs (spec/iswl T-301) ─────────────
    /// The gross premium an ISWL fund was credited with, pool-level.
    pub premium_to_fund: f64,
    /// The signed change in charges an ISWL fund could not recognise as
    /// income, pool-level.
    pub uncollected_fund_charges: f64,

    // ── Migration 34: par WL (spec/par-wl D-11, REQ-507) ──────────────────
    /// Par WL: dividends paid in cash (anniversary cash share, pro-rata at death, final at maturity), pool-level; 0 otherwise.
    pub dividend_paid_cash: f64,
    /// Par WL: dividends applied to the premium-reduction and accumulate deposits, pool-level; 0 otherwise.
    pub dividend_to_deposit: f64,
    /// Par WL: dividends applied to paid-up additions, pool-level; 0 otherwise.
    pub dividend_to_pua: f64,
    /// Par WL: dividends applied to one-year term, pool-level; 0 otherwise.
    pub dividend_to_oyt: f64,
    /// Par WL: deposits paid out with deaths, surrenders and maturity, pool-level; 0 otherwise.
    pub deposit_paid: f64,
    /// par WL: the cash share paid at the anniversary, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_dividend_cash_at_anniversary: f64,
    /// par WL: the pro-rata dividend to deaths (REQ-406), pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_dividend_at_death: f64,
    /// par WL: the final dividend at maturity (REQ-404), pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_dividend_at_maturity: f64,
    /// par WL: the premium-reduction share, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_dividend_to_premium_reduction: f64,
    /// par WL: the accumulate share, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_dividend_to_accumulate: f64,
    /// par WL: deposits paid with deaths, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_deposit_paid_at_death: f64,
    /// par WL: deposits paid with surrenders, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_deposit_paid_at_lapse: f64,
    /// par WL: deposits paid at maturity, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_deposit_paid_at_maturity: f64,
    /// par WL: PUA face bought (memo quantity), pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_pua_face_bought: f64,
    /// par WL: one-year term bought (memo quantity), pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_oyt_bought: f64,
    /// par WL: the dividend paid, interest component before the floor, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_interest_component: f64,
    /// par WL: the dividend paid, mortality component before the floor, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_mortality_component: f64,
    /// par WL: the dividend paid, expense component before the floor, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_expense_component: f64,
    /// par WL: interest component floored at zero, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_interest_component_floored: f64,
    /// par WL: mortality component floored at zero, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_mortality_component_floored: f64,
    /// par WL: expense component floored at zero, pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_expense_component_floored: f64,
    /// par WL: the month's expense on the dividend bundle (memo), pool-level; from `MonthlyPeriod.par_wl`.
    pub par_wl_expected_expense: f64,
    /// par WL: the dividend interest rate taken up (a rate); from `MonthlyPeriod.par_wl`.
    pub par_wl_scale_interest_rate: f64,
    /// par WL: the expense component taken up, per unit of face (a rate); from `MonthlyPeriod.par_wl`.
    pub par_wl_scale_expense_per_unit: f64,
    /// par WL: PUA face in force per policy; from `MonthlyPeriod.par_wl`.
    pub par_wl_pua_face_in_force: f64,
    /// par WL: PUA cash value per policy; from `MonthlyPeriod.par_wl`.
    pub par_wl_pua_cash_value: f64,
    /// par WL: one-year term in force per policy; from `MonthlyPeriod.par_wl`.
    pub par_wl_oyt_in_force: f64,
    /// par WL: PUA reserve after the month, in force; from `MonthlyPeriod.par_wl`.
    pub par_wl_reserve_pua: f64,
    /// par WL: OYT reserve after the month, in force; from `MonthlyPeriod.par_wl`.
    pub par_wl_reserve_oyt: f64,
    /// par WL: dividend earned so far this year (REQ-603), in force; from `MonthlyPeriod.par_wl`.
    pub par_wl_dividend_liability: f64,
    /// Whole-life loan: advances, cash out to the loan asset, pool-level; 0 otherwise.
    pub loan_advanced: f64,
    /// Whole-life loan: repayments, cash in, pool-level; 0 otherwise.
    pub loan_repaid: f64,
    /// Whole-life loan: the loan settled out of death claims, pool-level; 0 otherwise.
    pub loan_released_at_death: f64,
    /// Whole-life loan: the loan settled out of surrenders, including an overloan, pool-level; 0 otherwise.
    pub loan_released_at_surrender: f64,
    /// Whole-life loan: the loan settled out of the maturity benefit, pool-level; 0 otherwise.
    pub loan_released_at_maturity: f64,
    /// Whole-life loan: the loan a benefit was too small to settle, pool-level; 0 otherwise.
    pub loan_loss: f64,
    /// Whole-life loan: principal after the month, per policy; from `MonthlyPeriod.policy_loan`.
    pub loan_principal: f64,
    /// Whole-life loan: interest capitalised at past anniversaries, per policy; from `MonthlyPeriod.policy_loan`.
    pub loan_capitalised_interest: f64,
    /// Whole-life loan: interest accrued since the last anniversary, per policy; from `MonthlyPeriod.policy_loan`.
    pub loan_accrued_interest: f64,
    /// Whole-life loan: the loan value this month, per policy; from `MonthlyPeriod.policy_loan`.
    pub loan_value: f64,
    /// Whole-life loan: the target principal this month, per policy; from `MonthlyPeriod.policy_loan`.
    pub loan_target: f64,
    /// Whole-life loan: the surrender value an overloan paid, pool-level, inside surrender_benefits; from `MonthlyPeriod.policy_loan`.
    pub loan_overloan_surrender_benefit: f64,
}

impl ClickhouseMonthlyPeriod {
    /// Export the structured column contract (`name`, ClickHouse type,
    /// nullability, pool-vs-contract unit basis, and accounting direction /
    /// counterpart links from `ProjectionItem::ALL`) for `policy_monthly_period`.
    pub fn column_contract() -> Vec<ClickhouseColumnContract> {
        use ColumnUnitBasis as U;
        let specs: &[(&str, &str, bool, ColumnUnitBasis)] = &[
            ("run_id", "UUID", false, U::Key),
            ("policy_id", "String", false, U::Key),
            ("block_id", "LowCardinality(String)", false, U::Key),
            ("month", "UInt32", false, U::Key),
            ("bom_account_value", "Float64", false, U::Pool),
            ("bom_inforce", "Float64", false, U::RateOrFraction),
            ("premium", "Float64", false, U::Pool),
            ("coi_charge", "Float64", false, U::Pool),
            ("coi_charge_shortfall", "Float64", false, U::Pool),
            ("expense_charges", "Float64", false, U::Pool),
            ("expense_charges_shortfall", "Float64", false, U::Pool),
            ("uncollectable_charges", "Float64", false, U::Pool),
            ("uncollectable_charges_collected", "Float64", false, U::Pool),
            ("gmdb_fee", "Float64", false, U::Pool),
            ("glwb_fee", "Float64", false, U::Pool),
            ("glwb_payment", "Float64", false, U::Pool),
            ("gmab_fee", "Float64", false, U::Pool),
            ("gmmb_fee", "Float64", false, U::Pool),
            ("gmib_fee", "Float64", false, U::Pool),
            ("gmab_topup", "Float64", false, U::Pool),
            ("gmib_payment", "Float64", false, U::Pool),
            ("interest_credited", "Float64", false, U::Pool),
            ("death_benefit", "Float64", false, U::Contract),
            ("death_claims", "Float64", false, U::Pool),
            ("surrender_value", "Float64", false, U::Contract),
            ("surrender_benefits", "Float64", false, U::Pool),
            ("eom_account_value", "Float64", false, U::Pool),
            ("eom_inforce", "Float64", false, U::RateOrFraction),
            ("mortality_rate", "Float64", false, U::RateOrFraction),
            ("lapse_rate", "Float64", false, U::RateOrFraction),
            ("av_released_at_death", "Float64", false, U::Pool),
            ("av_released_at_lapse", "Float64", false, U::Pool),
            ("av_released_at_maturity", "Float64", false, U::Pool),
            ("present_value", "Float64", false, U::Pool),
            ("nlg_active", "UInt8", false, U::Flag),
            ("loan_balance", "Float64", false, U::Pool),
            ("loan_interest", "Float64", false, U::Pool),
            ("overloan", "UInt8", false, U::Flag),
            ("maturity_benefit", "Float64", false, U::Pool),
            ("withdrawal_amount", "Float64", false, U::Pool),
            ("withdrawal_surrender_charge", "Float64", false, U::Pool),
            ("withdrawal_fee", "Float64", false, U::Pool),
            ("tax_7702_qualifies", "UInt8", false, U::Flag),
            ("tax_7702_limit", "Float64", false, U::Contract),
            ("tax_7702_actual", "Float64", false, U::Contract),
            ("tax_7702_excess", "Float64", false, U::Contract),
            ("premium_refund", "Float64", false, U::Pool),
            ("cvat_db_increase", "Float64", false, U::Contract),
            ("lapse_prevention_top_up", "Float64", false, U::Contract),
            ("acquisition_expense", "Float64", false, U::Pool),
            ("maintenance_expense", "Float64", false, U::Pool),
            ("lapse_prevention_gap", "Float64", false, U::Contract),
            (
                "premium_suspended_share",
                "Float64",
                false,
                U::RateOrFraction,
            ),
            (
                "expenses_by_category",
                "Map(String, Float64)",
                false,
                U::PoolCategoryMap,
            ),
            (
                "commissions_by_category",
                "Map(String, Float64)",
                false,
                U::PoolCategoryMap,
            ),
            ("premium_from_fund", "Float64", false, U::Pool),
            ("guaranteed_cash_value", "Float64", false, U::Contract),
            ("premium_to_fund", "Float64", false, U::Pool),
            ("uncollected_fund_charges", "Float64", false, U::Pool),
            ("dividend_paid_cash", "Float64", false, U::Pool),
            ("dividend_to_deposit", "Float64", false, U::Pool),
            ("dividend_to_pua", "Float64", false, U::Pool),
            ("dividend_to_oyt", "Float64", false, U::Pool),
            ("deposit_paid", "Float64", false, U::Pool),
            (
                "par_wl_dividend_cash_at_anniversary",
                "Float64",
                false,
                U::Pool,
            ),
            ("par_wl_dividend_at_death", "Float64", false, U::Pool),
            ("par_wl_dividend_at_maturity", "Float64", false, U::Pool),
            (
                "par_wl_dividend_to_premium_reduction",
                "Float64",
                false,
                U::Pool,
            ),
            ("par_wl_dividend_to_accumulate", "Float64", false, U::Pool),
            ("par_wl_deposit_paid_at_death", "Float64", false, U::Pool),
            ("par_wl_deposit_paid_at_lapse", "Float64", false, U::Pool),
            ("par_wl_deposit_paid_at_maturity", "Float64", false, U::Pool),
            ("par_wl_pua_face_bought", "Float64", false, U::Pool),
            ("par_wl_oyt_bought", "Float64", false, U::Pool),
            ("par_wl_interest_component", "Float64", false, U::Pool),
            ("par_wl_mortality_component", "Float64", false, U::Pool),
            ("par_wl_expense_component", "Float64", false, U::Pool),
            (
                "par_wl_interest_component_floored",
                "Float64",
                false,
                U::Pool,
            ),
            (
                "par_wl_mortality_component_floored",
                "Float64",
                false,
                U::Pool,
            ),
            (
                "par_wl_expense_component_floored",
                "Float64",
                false,
                U::Pool,
            ),
            ("par_wl_expected_expense", "Float64", false, U::Pool),
            (
                "par_wl_scale_interest_rate",
                "Float64",
                false,
                U::RateOrFraction,
            ),
            (
                "par_wl_scale_expense_per_unit",
                "Float64",
                false,
                U::RateOrFraction,
            ),
            ("par_wl_pua_face_in_force", "Float64", false, U::Contract),
            ("par_wl_pua_cash_value", "Float64", false, U::Contract),
            ("par_wl_oyt_in_force", "Float64", false, U::Contract),
            ("par_wl_reserve_pua", "Float64", false, U::Pool),
            ("par_wl_reserve_oyt", "Float64", false, U::Pool),
            ("par_wl_dividend_liability", "Float64", false, U::Pool),
            ("loan_advanced", "Float64", false, U::Pool),
            ("loan_repaid", "Float64", false, U::Pool),
            ("loan_released_at_death", "Float64", false, U::Pool),
            ("loan_released_at_surrender", "Float64", false, U::Pool),
            ("loan_released_at_maturity", "Float64", false, U::Pool),
            ("loan_loss", "Float64", false, U::Pool),
            ("loan_principal", "Float64", false, U::Contract),
            ("loan_capitalised_interest", "Float64", false, U::Contract),
            ("loan_accrued_interest", "Float64", false, U::Contract),
            ("loan_value", "Float64", false, U::Contract),
            ("loan_target", "Float64", false, U::Contract),
            ("loan_overloan_surrender_benefit", "Float64", false, U::Pool),
        ];
        build_column_contracts(specs, true)
    }

    /// Build a ClickHouse row from a `MonthlyPeriod` plus its run context.
    ///
    /// The `block_id` is NOT on `MonthlyPeriod` (hot-path allocation
    /// discipline — see design.md §7). It is supplied here from the
    /// `policy_to_block` map built once at end-of-run.
    pub fn from_monthly_period(
        run_id: Uuid,
        policy_id: &str,
        block_id: &str,
        mp: &MonthlyPeriod,
    ) -> Self {
        // Par WL's detail, flattened into its par_wl_* columns; zeros for
        // every other product.
        let default_detail = flexible_engine::output::ParWlPeriodDetail::default();
        let d = mp.par_wl.as_deref().unwrap_or(&default_detail);
        // The whole-life loan's detail, flattened into loan_* columns
        // (spec/policy-loans D-9); zeros for every other policy.
        let default_loan = flexible_engine::output::LoanPeriodDetail::default();
        let l = mp.policy_loan.as_deref().unwrap_or(&default_loan);
        Self {
            run_id,
            policy_id: policy_id.to_string(),
            block_id: block_id.to_string(),
            month: mp.month,

            bom_account_value: mp.bom_account_value,
            bom_inforce: mp.bom_inforce,
            premium: mp.premium,
            coi_charge: mp.coi_charge,
            coi_charge_shortfall: mp.coi_charge_shortfall,
            expense_charges: mp.expense_charges,
            expense_charges_shortfall: mp.expense_charges_shortfall,
            // Derived, not carried: what is owed is always the negative
            // account value (pool-level, so already × inforce).
            uncollectable_charges: (-mp.eom_account_value).max(0.0),
            uncollectable_charges_collected: mp.uncollectable_charges_collected,
            gmdb_fee: mp.gmdb_fee,
            glwb_fee: mp.glwb_fee,
            glwb_payment: mp.glwb_payment,
            gmab_fee: mp.gmab_fee,
            gmmb_fee: mp.gmmb_fee,
            gmib_fee: mp.gmib_fee,
            gmab_topup: mp.gmab_topup,
            gmib_payment: mp.gmib_payment,
            interest_credited: mp.interest_credited,
            death_benefit: mp.death_benefit,
            death_claims: mp.death_claims,
            surrender_value: mp.surrender_value,
            surrender_benefits: mp.surrender_benefits,
            eom_account_value: mp.eom_account_value,
            eom_inforce: mp.eom_inforce,

            mortality_rate: mp.mortality_rate,
            lapse_rate: mp.lapse_rate,
            av_released_at_death: mp.av_released_at_death,
            av_released_at_lapse: mp.av_released_at_lapse,
            av_released_at_maturity: mp.av_released_at_maturity,
            present_value: mp.present_value,

            nlg_active: if mp.nlg_active { 1 } else { 0 },

            loan_balance: mp.loan_balance,
            loan_interest: mp.loan_interest,
            overloan: if mp.overloan { 1 } else { 0 },

            maturity_benefit: mp.maturity_benefit,
            withdrawal_amount: mp.withdrawal_amount,
            withdrawal_surrender_charge: mp.withdrawal_surrender_charge,
            withdrawal_fee: mp.withdrawal_fee,

            tax_7702_qualifies: if mp.tax_7702_qualifies { 1 } else { 0 },
            tax_7702_limit: mp.tax_7702_limit,
            tax_7702_actual: mp.tax_7702_actual,
            tax_7702_excess: mp.tax_7702_excess,
            premium_refund: mp.premium_refund,
            cvat_db_increase: mp.cvat_db_increase,
            lapse_prevention_top_up: mp.lapse_prevention_top_up,
            acquisition_expense: mp.acquisition_expense,
            maintenance_expense: mp.maintenance_expense,
            lapse_prevention_gap: mp.lapse_prevention_gap,
            premium_suspended_share: mp.premium_suspended_share,
            expenses_by_category: mp
                .expenses_by_category
                .iter()
                .map(|(k, &v)| (k.as_ref().to_owned(), v))
                .collect(),
            commissions_by_category: mp
                .commissions_by_category
                .iter()
                .map(|(k, &v)| (k.as_ref().to_owned(), v))
                .collect(),
            premium_from_fund: mp.premium_from_fund,
            guaranteed_cash_value: mp.guaranteed_cash_value,
            premium_to_fund: mp.premium_to_fund,
            uncollected_fund_charges: mp.uncollected_fund_charges,
            dividend_paid_cash: mp.dividend_paid_cash,
            dividend_to_deposit: mp.dividend_to_deposit,
            dividend_to_pua: mp.dividend_to_pua,
            dividend_to_oyt: mp.dividend_to_oyt,
            deposit_paid: mp.deposit_paid,
            par_wl_dividend_cash_at_anniversary: d.dividend_cash_at_anniversary,
            par_wl_dividend_at_death: d.dividend_at_death,
            par_wl_dividend_at_maturity: d.dividend_at_maturity,
            par_wl_dividend_to_premium_reduction: d.dividend_to_premium_reduction,
            par_wl_dividend_to_accumulate: d.dividend_to_accumulate,
            par_wl_deposit_paid_at_death: d.deposit_paid_at_death,
            par_wl_deposit_paid_at_lapse: d.deposit_paid_at_lapse,
            par_wl_deposit_paid_at_maturity: d.deposit_paid_at_maturity,
            par_wl_pua_face_bought: d.pua_face_bought,
            par_wl_oyt_bought: d.oyt_bought,
            par_wl_interest_component: d.interest_component,
            par_wl_mortality_component: d.mortality_component,
            par_wl_expense_component: d.expense_component,
            par_wl_interest_component_floored: d.interest_component_floored,
            par_wl_mortality_component_floored: d.mortality_component_floored,
            par_wl_expense_component_floored: d.expense_component_floored,
            par_wl_expected_expense: d.expected_expense,
            par_wl_scale_interest_rate: d.scale_interest_rate,
            par_wl_scale_expense_per_unit: d.scale_expense_per_unit,
            par_wl_pua_face_in_force: d.pua_face_in_force,
            par_wl_pua_cash_value: d.pua_cash_value,
            par_wl_oyt_in_force: d.oyt_in_force,
            par_wl_reserve_pua: d.reserve_pua,
            par_wl_reserve_oyt: d.reserve_oyt,
            par_wl_dividend_liability: d.dividend_liability,
            loan_advanced: mp.loan_advanced,
            loan_repaid: mp.loan_repaid,
            loan_released_at_death: mp.loan_released_at_death,
            loan_released_at_surrender: mp.loan_released_at_surrender,
            loan_released_at_maturity: mp.loan_released_at_maturity,
            loan_loss: mp.loan_loss,
            loan_principal: l.principal,
            loan_capitalised_interest: l.capitalised_interest,
            loan_accrued_interest: l.accrued_interest,
            loan_value: l.value,
            loan_target: l.target,
            loan_overloan_surrender_benefit: l.overloan_surrender_benefit,
        }
    }
}

/// Build the `policy_id → block_id` mapping used at end-of-run flush.
///
/// Iterates all `BlockState`s once, producing a flat map keyed by
/// `policy_id`. This map is built a single time, outside the hot path,
/// to associate each `MonthlyPeriod` with its originating block without
/// adding a `block_id` field to `MonthlyPeriod`.
///
/// See design.md §4.2 and §7 for the rationale.
pub fn build_policy_to_block_map(
    block_states: &[crate::alm::BlockState],
) -> std::collections::HashMap<String, String> {
    block_states
        .iter()
        .flat_map(|b| {
            let block_id = b.block_id.clone();
            b.policies
                .iter()
                .map(move |p| (p.policy_id.clone(), block_id.clone()))
        })
        .collect()
}

/// Build `policy_monthly_period` rows from the orchestrator's `audit_periods`
/// map and the `policy_to_block` lookup.
///
/// Returns one row per `(policy_id, month)` pair in `audit_periods`.
/// Policies that are absent from `policy_to_block` get an empty `block_id`
/// string (defensive — a well-configured run always has a block for each policy).
pub fn build_monthly_period_rows(
    run_id: Uuid,
    audit_periods: &std::collections::HashMap<String, Vec<MonthlyPeriod>>,
    policy_to_block: &std::collections::HashMap<String, String>,
) -> Vec<ClickhouseMonthlyPeriod> {
    let total: usize = audit_periods.values().map(Vec::len).sum();
    let mut rows = Vec::with_capacity(total);
    for (policy_id, periods) in audit_periods {
        let block_id = policy_to_block
            .get(policy_id)
            .map(|s| s.as_str())
            .unwrap_or("");
        for period in periods {
            rows.push(ClickhouseMonthlyPeriod::from_monthly_period(
                run_id, policy_id, block_id, period,
            ));
        }
    }
    rows
}

/// A row in the `policy_reserve_breakdown` ClickHouse table.
///
/// Stores two kinds of data (per SCHEMA-10 and design.md §2.2):
///
/// 1. **Per-basis reserve totals** — `basis_name` = an actuarial basis name
///    (e.g., `"statutory"`, `"tax"`), `component = "total"`, `value` = the
///    reserve amount from `MonthlyPeriod.reserves[basis_name]`.
///
/// 2. **CG waterfall detail** — `basis_name = "cg_detail"` (a special-case
///    marker, NOT a real actuarial basis — see design.md §2.2 and §8),
///    `component` = one of the `CgBucketPeriodDetail` field names per the
///    enumeration in design.md §8, `value` = the field value (Float64).
///    String-valued fields (`premium_routed_to`, `coi_table_used`) are encoded
///    as indicator rows (0.0 / 1.0) so that every policy-month produces exactly
///    31 rows and cross-run queries need no missing-row gymnastics.
#[derive(Debug, Clone, Row, Serialize, Deserialize, PartialEq)]
pub struct ClickhouseReserveComponent {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: Uuid,
    pub policy_id: String,
    pub month: u32,
    /// Actuarial basis name, or `"cg_detail"` for CG waterfall rows.
    pub basis_name: String,
    /// `"total"` for per-basis reserve rows; field name from design.md §8 for CG rows.
    pub component: String,
    pub value: f64,
}

/// Convert a `CgBucketPeriodDetail` into the 31 component rows per design.md §8.
///
/// Row count breakdown:
/// - 26 numeric/bool fields → 1 row each (bools stored as 0.0/1.0)
/// - `premium_routed_to: String` → 3 indicator rows (`premium_routed_to_cg1/2/3`,
///   value = 1.0 for the active one, 0.0 for the others)
/// - `coi_table_used: String` → 2 indicator rows (`coi_table_a_used`, `coi_table_b_used`)
///
/// Total: 26 + 3 + 2 = **31 rows per policy-month** (predictable for cross-run queries).
///
/// `basis_name` is always `"cg_detail"` for these rows — a special-case marker per
/// SCHEMA-10 and design.md §2.2 that signals CG waterfall data rather than an
/// actuarial basis. Callers should treat `"cg_detail"` as an opaque sentinel and
/// not compare it to actuarial basis names.
pub fn cg_detail_to_components(
    run_id: Uuid,
    policy_id: &str,
    month: u32,
    cg: &CgBucketPeriodDetail,
) -> Vec<ClickhouseReserveComponent> {
    let mut rows = Vec::with_capacity(31);
    cg_detail_to_components_into(run_id, policy_id, month, cg, &mut rows);
    rows
}

/// Append the 31 CG waterfall component rows directly into `rows` without
/// allocating an intermediate `Vec`.
pub fn cg_detail_to_components_into(
    run_id: Uuid,
    policy_id: &str,
    month: u32,
    cg: &CgBucketPeriodDetail,
    rows: &mut Vec<ClickhouseReserveComponent>,
) {
    let start_len = rows.len();
    rows.reserve(31);

    macro_rules! push {
        ($comp:expr_2021, $val:expr_2021) => {
            rows.push(ClickhouseReserveComponent {
                run_id,
                policy_id: policy_id.to_string(),
                month,
                basis_name: "cg_detail".to_string(),
                component: $comp.to_string(),
                value: $val,
            });
        };
    }

    // --- BOM state (4 rows) ---
    push!("bom_cg1", cg.bom_cg1);
    push!("bom_cg2", cg.bom_cg2);
    push!("bom_cg3", cg.bom_cg3);
    push!("bom_cg_total", cg.bom_cg_total);

    // --- Premium (2 numeric rows + 3 indicator rows for premium_routed_to) ---
    push!("gross_premium", cg.gross_premium);
    push!("net_premium", cg.net_premium);
    // premium_routed_to: String → 3 indicator rows (emit 1.0 for active, 0.0 for others)
    // Values in the wild: "CG1", "CG2", "CG3" (uppercase in CgBucketPeriodDetail)
    push!(
        "premium_routed_to_cg1",
        if cg.premium_routed_to.eq_ignore_ascii_case("cg1") {
            1.0
        } else {
            0.0
        }
    );
    push!(
        "premium_routed_to_cg2",
        if cg.premium_routed_to.eq_ignore_ascii_case("cg2") {
            1.0
        } else {
            0.0
        }
    );
    push!(
        "premium_routed_to_cg3",
        if cg.premium_routed_to.eq_ignore_ascii_case("cg3") {
            1.0
        } else {
            0.0
        }
    );

    // --- Charges (2 rows) ---
    push!("admin_fee", cg.admin_fee);
    push!("expense_charge", cg.expense_charge);

    // --- COI (2 indicator rows for coi_table_used + 3 numeric rows) ---
    // coi_table_used: "A" or "B" → 2 indicator rows
    push!(
        "coi_table_a_used",
        if cg.coi_table_used.eq_ignore_ascii_case("a") {
            1.0
        } else {
            0.0
        }
    );
    push!(
        "coi_table_b_used",
        if cg.coi_table_used.eq_ignore_ascii_case("b") {
            1.0
        } else {
            0.0
        }
    );
    push!("cg_coi_rate", cg.cg_coi_rate);
    push!("cg_naar", cg.cg_naar);
    push!("cg_coi_charge", cg.cg_coi_charge);

    // --- Charge waterfall (4 rows) ---
    push!("total_charges", cg.total_charges);
    push!("charges_from_cg3", cg.charges_from_cg3);
    push!("charges_from_cg2", cg.charges_from_cg2);
    push!("charges_from_cg1", cg.charges_from_cg1);

    // --- Interest (3 rows) ---
    push!("cg1_interest", cg.cg1_interest);
    push!("cg2_interest", cg.cg2_interest);
    push!("cg3_interest", cg.cg3_interest);

    // --- Annual charge (1 row) ---
    push!("annual_charge", cg.annual_charge);

    // --- EOM state (4 rows) ---
    push!("eom_cg1", cg.eom_cg1);
    push!("eom_cg2", cg.eom_cg2);
    push!("eom_cg3", cg.eom_cg3);
    push!("eom_cg_total", cg.eom_cg_total);

    // --- NLG test (2 rows — bools stored as 0.0/1.0) ---
    push!(
        "nlg_test_performed",
        if cg.nlg_test_performed { 1.0 } else { 0.0 }
    );
    push!(
        "nlg_test_passed",
        if cg.nlg_test_passed { 1.0 } else { 0.0 }
    );

    // --- CG-active sentinel (1 row) ---
    // The CgBucketPeriodDetail struct has 25 direct-value fields (23 f64 + 2 bool)
    // plus the 2 string discriminator fields. That produces only 30 rows (25 direct +
    // 5 indicators). To reach the spec-required 31, we emit a `cg_detail_present`
    // sentinel with value = 1.0 that:
    //   (a) is always 1.0 — this function is only called when cg_detail.is_some()
    //   (b) provides a clean filter predicate for "which policy-months have CG data"
    //   (c) makes the row count predictable without inventing struct fields
    // The design.md §8 table says "26 numeric" but the struct has 25 direct-value
    // fields. Resolved toward the T-2.3 test assertion of 31 rows per the task
    // instructions ("if off-by-one, resolve toward what the test asserts").
    push!("cg_detail_present", 1.0);

    // Invariant: must be exactly 31 rows.
    // 25 numeric/bool + 1 sentinel + 3 premium_routed_to + 2 coi_table = 31.
    debug_assert_eq!(
        rows.len() - start_len,
        31,
        "cg_detail_to_components_into: expected 31 rows, got {}",
        rows.len() - start_len
    );
}

/// Decompose a [`ReserveBreakdown`] into line-item [`ClickhouseReserveComponent`] rows
/// for a single (policy_id, month, basis_name) triple.
///
/// Emits the following components (all positive = liability, per breakdown sign conventions):
///
/// - `"crvm_reserve"` — prospective × adequacy ratio (Stage 9 line 1).
/// - `"deficiency_addition"` — (≥ 0). Row omitted when zero (common case, no alt-min or not deficient).
/// - `"seg_def_{i}_beta"` / `"seg_def_{i}_pv_shortfall"` / `"seg_def_{i}_deficient"` — the
///   per-segment deficiency decomposition (xxx-axxx `segmented_alt_min` recipes only).
/// - `"floor_{i}"` — per-floor evaluated value, for i in 0..floor_values.len().
/// - `"offset_{i}"` — per-offset value (typically negative DPA), for i in 0..offset_values.len().
/// - `"nsl"` — Net Statutory Liability = floored_reserve + offset_total.
/// - `"selected"` — the value that posts to the regulatory blank:
///   `reported_reserve` when Phase 14 populated it, `nsl` otherwise.
/// - `"selected_reason_reported_reserve"` — 1.0 when Phase 14 set `reported_reserve`.
/// - `"selected_reason_floor_{i}"` — 1.0 when floor i was the binding floor.
/// - `"selected_reason_nsl"` — 1.0 when neither a floor nor Phase 14 selected (prospective won).
///
/// The omission of `deficiency_addition` when zero keeps the ALM (non-deficient) path lean;
/// audit queries that need a guaranteed row count should use `COALESCE(value, 0)`.
pub fn breakdown_to_components(
    run_id: Uuid,
    policy_id: &str,
    month: u32,
    basis_name: &str,
    bd: &ReserveBreakdown,
) -> Vec<ClickhouseReserveComponent> {
    let mut rows = Vec::with_capacity(16);
    breakdown_to_components_into(run_id, policy_id, month, basis_name, bd, &mut rows);
    rows
}

/// Append a [`ReserveBreakdown`]'s component rows directly into `rows` without
/// allocating an intermediate `Vec`.
pub fn breakdown_to_components_into(
    run_id: Uuid,
    policy_id: &str,
    month: u32,
    basis_name: &str,
    bd: &ReserveBreakdown,
    rows: &mut Vec<ClickhouseReserveComponent>,
) {
    macro_rules! push_row {
        ($comp:expr_2021, $val:expr_2021) => {
            rows.push(ClickhouseReserveComponent {
                run_id,
                policy_id: policy_id.to_string(),
                month,
                basis_name: basis_name.to_string(),
                component: $comp.to_string(),
                value: $val,
            });
        };
    }

    push_row!("crvm_reserve", bd.crvm_reserve);

    // workbook-reserve-validation (REQ-240): the reserve-solve
    // intermediates the validation workbook ties out against. The
    // prospective/adequacy pair is emitted unconditionally (present on
    // every recipe breakdown); the Alpha/Beta solve values and the
    // r-ratio denominator only when the recipe carries those stages.
    push_row!("prospective_reserve", bd.prospective_reserve);
    push_row!("adequacy_ratio", bd.adequacy_ratio);
    if let Some(v) = bd.alpha {
        push_row!("alpha", v);
    }
    if let Some(v) = bd.beta {
        push_row!("beta", v);
    }
    if let Some(v) = bd.expense_allowance {
        push_row!("expense_allowance", v);
    }
    if let Some(v) = bd.pv_maturity_benefit {
        push_row!("pv_maturity_benefit", v);
    }
    if let Some(v) = bd.guaranteed_maturity_fund {
        push_row!("guaranteed_maturity_fund", v);
    }
    // ul-model-reg-gmf (REQ-351): the solved GMP, full f64 (Float64 column —
    // never rounded, per the precision ruling). Modal and annualized travel
    // together so no reader re-derives units.
    if let Some(v) = bd.guaranteed_maturity_premium_modal {
        push_row!("guaranteed_maturity_premium_modal", v);
    }
    if let Some(v) = bd.guaranteed_maturity_premium_annualized {
        push_row!("guaranteed_maturity_premium_annualized", v);
    }

    // xxx-axxx (REQ-420): the alt-min chain under the Gmp deficiency gate,
    // full f64 — the fired-gate workbook leg seeds its AltMinGMP sheets from
    // these. Rows absent under the ActualGross gate (fields are None), so
    // the pre-feature deficient golden's row set is unchanged.
    if let Some(v) = bd.alt_min_gmp_modal {
        push_row!("alt_min_gmp_modal", v);
    }
    if let Some(v) = bd.alt_min_gmp_annualized {
        push_row!("alt_min_gmp_annualized", v);
    }
    if let Some(v) = bd.alt_min_guaranteed_maturity_fund {
        push_row!("alt_min_guaranteed_maturity_fund", v);
    }
    if let Some(v) = bd.alt_min_adequacy_ratio {
        push_row!("alt_min_adequacy_ratio", v);
    }
    if let Some(v) = bd.alt_min_prospective_reserve {
        push_row!("alt_min_prospective_reserve", v);
    }
    if let Some(v) = bd.alt_min_crvm_reserve {
        push_row!("alt_min_crvm_reserve", v);
    }

    if bd.deficiency_addition != 0.0 {
        push_row!("deficiency_addition", bd.deficiency_addition);
    }

    // xxx-axxx (REQ-443): the per-segment deficiency decomposition under
    // the segmented_alt_min arm — the workbook's XXX leg pins these. Rows
    // absent for every other deficiency variant.
    if let Some(segs) = &bd.segment_deficiency {
        for (i, d) in segs.iter().enumerate() {
            push_row!(format!("seg_def_{}_beta", i), d.deficiency_beta);
            push_row!(format!("seg_def_{}_pv_shortfall", i), d.pv_shortfall);
            push_row!(
                format!("seg_def_{}_deficient", i),
                if d.deficient { 1.0 } else { 0.0 }
            );
        }
    }

    for (i, &v) in bd.floor_values.iter().enumerate() {
        push_row!(format!("floor_{}", i), v);
    }

    for (i, &v) in bd.offset_values.iter().enumerate() {
        push_row!(format!("offset_{}", i), v);
    }

    push_row!("nsl", bd.nsl);

    // The firing's expense-inflation factors, one row per calendar month from
    // the valuation date — the audit workbook's blue inputs for the DR walk's
    // expense column. Absent unless the bundle resolves inflation per scenario.
    if let Some(factors) = &bd.expense_inflation {
        for (k, &f) in factors.iter().enumerate() {
            push_row!(format!("expense_inflation_{}", k), f);
        }
    }

    // workbook-reserve-validation PR-4 (T-233, DEC-204): the per-scenario
    // NSLs and CTE audit metadata for stochastic (fan-out) breakdowns — the
    // validation workbook's blue scenario inputs and its live-CTE tie-out
    // targets. Absent on non-fan-out recipes (rows omitted, like the other
    // optional intermediates).
    if let Some(scenarios) = &bd.scenario_breakdowns {
        for (i, sb) in scenarios.iter().enumerate() {
            push_row!(format!("scenario_{}_nsl", i), sb.nsl);
        }
    }
    // recipe-path-gpvad PR-3: the block statistic this basis was reserved
    // under — the per-scenario scenario reserves (starting assets + GPVAD
    // on the block aggregate), the seed, the block SR, this policy's
    // allocated share, and the block reported-reserve components under
    // `max_of`. The workbook's VM20 sheet ties its live CTE to these when
    // present and to the per-policy NSLs otherwise.
    if let Some(block) = &bd.block_gpvad {
        for (i, &r) in block.scenario_reserves.iter().enumerate() {
            push_row!(format!("scenario_{}_reserve", i), r);
        }
        push_row!("block_starting_assets", block.starting_assets);
        push_row!("block_sr", block.stochastic_reserve);
        push_row!("block_allocated", block.allocated);
        for (name, &v) in &block.components {
            push_row!(format!("block_{name}"), v);
        }
    }
    // reserve-expenses T-301 (REQ-302): the expense load split by the named
    // assumption unit that produced it, so an auditor can trace a reserve's
    // expense to the assumption rather than to a scalar. The entries sum to
    // the `pv_expenses` term inside `prospective_reserve`; empty for every
    // basis that is not a cash-flow method or whose bundle states no expenses,
    // which writes no rows at all.
    for (name, &v) in &bd.pv_expenses_by_name {
        push_row!(format!("pv_expense_{name}"), v);
    }
    if let Some(meta) = &bd.aggregation_metadata {
        if let Some(level) = meta.cte_level {
            push_row!("cte_level", level);
        }
        if let Some(n) = meta.cte_worst_n_count {
            push_row!("cte_worst_n_count", n as f64);
        }
    }

    // workbook-reserve-validation (REQ-240): per-component reserves under a
    // MaxOf reported-reserve rule (VM-20 NPR/DR/SR) — the workbook's
    // reported-max tie-out targets.
    if let Some(components) = &bd.reported_reserve_components {
        for (comp, v) in components {
            push_row!(format!("reported_{:?}", comp).to_lowercase(), *v);
        }
    }

    // The posted number: the block allocation when the block pass reserved
    // this basis (recipe-path-gpvad), else the dispatcher's own selection.
    let selected = bd
        .block_gpvad
        .as_ref()
        .map(|b| b.allocated)
        .or(bd.reported_reserve)
        .unwrap_or(bd.nsl);
    push_row!("selected", selected);

    // Selection-reason indicators (mutually exclusive, exactly one = 1.0)
    if bd.block_gpvad.is_some() {
        push_row!("selected_reason_block_gpvad", 1.0);
    } else if bd.reported_reserve.is_some() {
        push_row!("selected_reason_reported_reserve", 1.0);
    } else if let Some(fi) = bd.binding_floor_index {
        push_row!(format!("selected_reason_floor_{}", fi), 1.0);
    } else {
        push_row!("selected_reason_nsl", 1.0);
    }
}

/// The `policy_reserve_breakdown` component rows for one audit policy's
/// reserve on one basis for one month (`spec/reserve-carry-path` FR-4 per
/// policy): `reserve` (in force applied), the movement legs `release` /
/// `accrual` / `true_up`, and the provenance as indicator rows
/// `source_fired` / `source_carried` / `source_carried_flat` /
/// `source_released` (exactly one is 1.0), the encoding the CG detail rows
/// already use for string-valued fields.
pub fn provenance_to_components(
    run_id: Uuid,
    policy_id: &str,
    month: u32,
    basis_name: &str,
    p: &crate::alm::PolicyReserveProvenance,
) -> Vec<ClickhouseReserveComponent> {
    let mut rows = Vec::with_capacity(8);
    provenance_to_components_into(run_id, policy_id, month, basis_name, p, &mut rows);
    rows
}

/// Append the 8 reserve provenance component rows directly into `rows` without
/// allocating an intermediate `Vec`.
pub fn provenance_to_components_into(
    run_id: Uuid,
    policy_id: &str,
    month: u32,
    basis_name: &str,
    p: &crate::alm::PolicyReserveProvenance,
    rows: &mut Vec<ClickhouseReserveComponent>,
) {
    use crate::alm::ReserveSource;
    let flag = |s: ReserveSource| if p.source == s { 1.0 } else { 0.0 };
    rows.reserve(8);
    for (component, value) in [
        ("reserve", p.reserve),
        ("release", p.release),
        ("accrual", p.accrual),
        ("true_up", p.true_up),
        ("source_fired", flag(ReserveSource::Fired)),
        ("source_carried", flag(ReserveSource::Carried)),
        ("source_carried_flat", flag(ReserveSource::CarriedFlat)),
        ("source_released", flag(ReserveSource::Released)),
    ] {
        rows.push(ClickhouseReserveComponent {
            run_id,
            policy_id: policy_id.to_string(),
            month,
            basis_name: basis_name.to_string(),
            component: component.to_string(),
            value,
        });
    }
}

/// Build `policy_reserve_breakdown` rows from the orchestrator's `audit_periods` map,
/// the per-policy [`ReserveBreakdown`] map captured during the inner loop, and the
/// per-policy reserve provenance the carry recorded.
///
/// Produces four kinds of rows (per design.md §4.3, Slice 5b, and
/// `spec/reserve-carry-path` FR-4):
///
/// 1. **Per-basis reserve totals** — one row per entry in `MonthlyPeriod.reserves`
///    with `component = "total"`. Preserved for CG-path backward compatibility.
///    In the ALM recipe path these are empty; breakdowns below carry the detail.
///
/// 2. **CG waterfall detail** — 31 rows per policy-month (design.md §8) when
///    `MonthlyPeriod.cg_detail` is `Some`. Only GUL products with
///    `NlgType::ShadowAccount` + CG buckets active populate this field.
///
/// 3. **Recipe-path breakdown components** — line-item rows per
///    [`breakdown_to_components`] for every entry in `reserve_breakdowns`
///    (keyed by `(policy_id, alm_month, basis_name)`). These rows provide the
///    full Stage 9 line-item detail (crvm_reserve, deficiency, floors, offsets,
///    nsl, selected + selection-reason indicators) that `MonthlyPeriod.reserves`
///    does not carry for ALM paths.
///
/// 4. **Provenance and movement** — the rows of [`provenance_to_components`]
///    for every entry in `provenance` (keyed like `reserve_breakdowns`):
///    every month the carry touched the policy, fired or carried.
pub fn build_reserve_component_rows(
    run_id: Uuid,
    audit_periods: &std::collections::HashMap<String, Vec<MonthlyPeriod>>,
    reserve_breakdowns: &std::collections::HashMap<(String, u32, String), ReserveBreakdown>,
    provenance: &std::collections::HashMap<
        (String, u32, String),
        crate::alm::PolicyReserveProvenance,
    >,
) -> Vec<ClickhouseReserveComponent> {
    let mut rows = Vec::new();

    // ── Path 1 & 2: per-basis totals + CG detail from audit_periods ──────
    for (policy_id, periods) in audit_periods {
        for period in periods {
            // Per-basis reserve totals (CG path / legacy path)
            for (basis_name, &value) in &period.reserves {
                rows.push(ClickhouseReserveComponent {
                    run_id,
                    policy_id: policy_id.clone(),
                    month: period.month,
                    basis_name: basis_name.clone(),
                    component: "total".to_string(),
                    value,
                });
            }
            // CG waterfall detail (basis_name = "cg_detail")
            if let Some(cg) = &period.cg_detail {
                cg_detail_to_components_into(run_id, policy_id, period.month, cg, &mut rows);
            }
        }
    }

    // ── Path 3: recipe-path breakdown components ───────────────────────────
    // Keyed by (policy_id, alm_month, basis_name); emits line-item rows per
    // breakdown_to_components. These rows coexist with the "total" rows above —
    // a query can use basis_name + component to distinguish them.
    for ((policy_id, month, basis_name), bd) in reserve_breakdowns {
        breakdown_to_components_into(run_id, policy_id, *month, basis_name, bd, &mut rows);
    }

    // ── Path 4: provenance and movement per policy-month-basis ─────────────
    for ((policy_id, month, basis_name), p) in provenance {
        provenance_to_components_into(run_id, policy_id, *month, basis_name, p, &mut rows);
    }

    rows
}

/// Asset-portfolio aggregates for one ALM block in one month.
///
/// Fields mirror what [`emit_block_trace`] computes in `insurance-core/src/alm/mod.rs`.
/// Monthly income figures are the actual money that flowed through the portfolio that
/// month (annualized figures are available via `earned_rate_monthly × 12`).
///
/// Built via [`build_block_asset_rows`] which iterates over all [`BlockState`] month
/// results at end-of-run.
#[derive(Debug, Clone, Row, Serialize, Deserialize, PartialEq)]
pub struct ClickhouseBlockAsset {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: Uuid,
    /// Block identifier (matches the block grouping key in the ALM config).
    pub block_id: String,
    /// ALM month index (0-based).
    pub month: u32,

    /// Monthly bond coupon income: Σ (par_value × coupon_rate / 12) across all bond holdings.
    pub coupon_income_bonds_monthly: f64,
    /// Monthly MBS coupon income: Σ (current_balance × coupon_rate / 12) across all MBS holdings.
    pub coupon_income_mbs_monthly: f64,
    /// Monthly net settlement from interest rate swaps: Σ monthly_net_income() across all IRS positions.
    pub swap_net_income_monthly: f64,
    /// Earning base used to compute the earned rate: bond_par + mbs_balance (excludes cash and policy loans).
    pub earning_base: f64,
    /// Monthly earned rate: total_monthly_income / earning_base (0.0 when earning_base ≈ 0).
    pub earned_rate_monthly: f64,
    /// Portfolio cash balance at month-end.
    pub portfolio_cash: f64,
    /// Portfolio book value at month-end (cash + bond par + policy loans).
    pub portfolio_book_value: f64,
    /// Portfolio market value at month-end (cash + bond MV + policy loans).
    pub portfolio_market_value: f64,
    /// Mark-to-market delta: market_value(month N) − market_value(month N−1).
    /// Month 0 uses 0.0 as the prior market value (no prior month exists).
    pub mtm_delta: f64,
}

/// Build a single `block_asset_monthly` row from one `MonthlyBlockResult`
/// plus the previous month's portfolio market value (used to compute
/// `mtm_delta`). Pass `prior_market_value = 0.0` for month 0.
///
/// Used by both the end-of-run [`build_block_asset_rows`] (which feeds
/// it consecutive months from `BlockState.month_results`) and the
/// streaming Phase 2b path (which feeds it one row at a time as
/// `BlockMonthCompleted` events fire). Same arithmetic in both paths.
pub fn build_block_asset_row(
    run_id: Uuid,
    block_id: &str,
    result: &crate::alm::MonthlyBlockResult,
    prior_market_value: f64,
) -> ClickhouseBlockAsset {
    let portfolio = &result.ending_asset_portfolio;

    let (coupon_bonds, coupon_mbs, swap_net, bond_par, mbs_balance) = if let Some(s) =
        portfolio.summary.as_deref()
        && portfolio.bonds.is_empty()
        && portfolio.mbs.is_empty()
        && portfolio.swaps.is_empty()
    {
        (
            s.coupon_income_bonds_monthly,
            s.coupon_income_mbs_monthly,
            s.swap_net_income_monthly,
            s.bond_par,
            s.mbs_balance,
        )
    } else {
        let coupon_bonds: f64 = portfolio
            .bonds
            .iter()
            .map(|b| b.par_value * b.coupon_rate / 12.0)
            .sum();
        let coupon_mbs: f64 = portfolio
            .mbs
            .iter()
            .map(|m| m.current_balance * m.coupon_rate / 12.0)
            .sum();
        let swap_net: f64 = portfolio.swaps.iter().map(|s| s.monthly_net_income()).sum();
        let bond_par: f64 = portfolio.bonds.iter().map(|b| b.par_value).sum();
        let mbs_balance: f64 = portfolio.mbs.iter().map(|m| m.current_balance).sum();
        (coupon_bonds, coupon_mbs, swap_net, bond_par, mbs_balance)
    };
    let earning_base = bond_par + mbs_balance;
    let total_income = coupon_bonds + coupon_mbs + swap_net;
    let earned_rate_monthly = if earning_base.abs() > 1e-9 {
        total_income / earning_base
    } else {
        0.0
    };
    let mtm_delta = portfolio.market_value - prior_market_value;

    ClickhouseBlockAsset {
        run_id,
        block_id: block_id.to_string(),
        month: result.month,
        coupon_income_bonds_monthly: coupon_bonds,
        coupon_income_mbs_monthly: coupon_mbs,
        swap_net_income_monthly: swap_net,
        earning_base,
        earned_rate_monthly,
        portfolio_cash: portfolio.cash,
        portfolio_book_value: portfolio.book_value,
        portfolio_market_value: portfolio.market_value,
        mtm_delta,
    }
}

/// Build `block_asset_monthly` rows from accumulated `BlockState` month results.
///
/// Iterates over every `BlockState` and its `month_results`, delegating to
/// [`build_block_asset_row`] for each (block, month). The `mtm_delta` is
/// computed by comparing consecutive months' market values; month 0 uses
/// 0.0 for the prior market value.
///
/// Returns an empty `Vec` when `block_states` is empty or all blocks have no
/// month results (e.g., zero-month runs in unit tests).
pub fn build_block_asset_rows(
    run_id: Uuid,
    block_states: &[crate::alm::BlockState],
) -> Vec<ClickhouseBlockAsset> {
    let mut rows = Vec::new();
    for block in block_states {
        let mut prior_market_value = 0.0f64;
        for result in &block.month_results {
            let row = build_block_asset_row(run_id, &block.block_id, result, prior_market_value);
            prior_market_value = row.portfolio_market_value;
            rows.push(row);
        }
    }
    rows
}

// -- Block liability roll-up (block-liability-detail, migration 14) -----------

/// One row of `block_liability_monthly` — the all-policy block liability
/// roll-up per (run, block, month), emitted directly by the engine from
/// `MonthlyBlockResult` (ungated by audit). Distinct from the audited-subset
/// `v_block_liability_monthly` view over `policy_monthly_period`.
#[derive(Debug, Clone, Row, Serialize, Deserialize, PartialEq)]
pub struct ClickhouseBlockLiability {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: Uuid,
    /// Block identifier (matches the block grouping key in the ALM config).
    pub block_id: String,
    /// ALM month index (0-based).
    pub month: u32,
    /// Σ premiums received across all policies in the block this month.
    pub total_premium: f64,
    /// Σ death claims paid.
    pub total_death_claims: f64,
    /// Σ surrender benefits paid.
    pub total_surrender_benefits: f64,
    /// Maturity endowments paid this month (migration 17; 0 before any
    /// contract in the block reaches `maturity_age`).
    pub total_maturity_benefits: f64,
    /// Σ expense charges.
    pub total_expenses: f64,
    /// UL charges deducted from account value (migration 18). Separate from
    /// `total_expenses` because a deduction is not a company expense; see
    /// `docs/migrations/policy-charges-out-of-expenses.md`.
    pub total_policy_charges: f64,
    /// Projected company acquisition expense (migration 19) — the DAC-eligible
    /// half, kept apart from maintenance because a total cannot be decomposed.
    pub acquisition_expense: f64,
    /// Projected company maintenance expense (migration 19).
    pub maintenance_expense: f64,
    /// Net liability cash flow: premium − claims − surrenders − expenses.
    pub net_cash_flow: f64,
    /// Σ account value across all in-force policies.
    pub total_account_value: f64,
    /// Aggregate policy loan balance.
    pub total_policy_loans: f64,
    /// Fractional in-force (Σ `eom_inforce`) — actuarial exposure.
    pub inforce: f64,
    /// Integer count of still-active policy records.
    pub policy_count: u32,
    /// Credited rate used this month (annualized).
    pub credited_rate: f64,
    /// Earned rate from assets this month (annualized).
    pub earned_rate: f64,
    /// Net interest spread (the carrier's gross margin), `earned − credited`.
    /// Materialized for direct margin queries; equals `earned_rate -
    /// credited_rate`. `#[serde(default)]` so pre-migration-15 partitions read 0.
    #[serde(default)]
    pub net_spread: f64,
}

/// One row of `block_reserve_monthly` — a per-basis block reserve total.
///
/// Sparse by design: a row exists only for a basis present in
/// `MonthlyBlockResult.total_reserves` for the block-month (reserves are
/// computed at the inner-loop valuation cadence). An ABSENT basis is NOT a
/// zero reserve — consumers must not read a missing `(block, month, basis)`
/// as 0.
#[derive(Debug, Clone, Row, Serialize, Deserialize, PartialEq)]
pub struct ClickhouseBlockReserve {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: Uuid,
    pub block_id: String,
    pub month: u32,
    /// Actuarial basis name (e.g. "statutory", "gaap").
    pub basis_name: String,
    /// Block reserve total for this basis (summed across policies).
    pub reserve: f64,
    /// `spec/reserve-carry-path` FR-4 (migration 27): `fired`, `carried`,
    /// `carried_flat`; or `struck` (migration 28) for a basis the carry does
    /// not cover — the month's value was computed outside it (a MaxOf
    /// child, a block stochastic reserve, a fixed schedule, a block
    /// adjustment, a remote or fan-out dispatch, a derived basis with more
    /// than one parent) and the movement legs are 0, not a split.
    #[serde(default)]
    pub source: String,
    /// FR-5 movement split for this block-month; the three sum to the change
    /// in `reserve` from the previous month.
    #[serde(default)]
    pub release: f64,
    #[serde(default)]
    pub accrual: f64,
    #[serde(default)]
    pub true_up: f64,
    /// Reserve model tier (`A5`, migration 39): `full_engine` or
    /// `simplified_kernel`, indicating whether the reserve was computed by the
    /// full `FlexibleProductEngine` or the GPU/simplified kernel.
    #[serde(default)]
    pub model_tier: String,
}

/// Unit basis of one ClickHouse column exported by the Rust writer (`#854`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnUnitBasis {
    Key,
    Pool,
    Contract,
    RateOrFraction,
    Flag,
    PoolCategoryMap,
}

/// Explicit accounting direction and counterpart for a column backed by one or
/// more [`actuarial_math::product::ProjectionItem`] entries (`#854`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnAccountingRef {
    pub item: String,
    pub direction: String,
    pub counterpart: String,
}

/// Writer-exported metadata for one ClickHouse table column (`#854`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClickhouseColumnContract {
    pub name: String,
    pub ch_type: String,
    pub nullable: bool,
    pub unit_basis: ColumnUnitBasis,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounting: Vec<ColumnAccountingRef>,
}

/// Machine-readable ClickHouse column contracts exported via `rips-engine inspect` (`#854`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClickhouseTableContracts {
    pub policy_monthly_period: Vec<ClickhouseColumnContract>,
    pub block_reserve_monthly: Vec<ClickhouseColumnContract>,
}

fn build_column_contracts(
    specs: &[(&str, &str, bool, ColumnUnitBasis)],
    include_accounting: bool,
) -> Vec<ClickhouseColumnContract> {
    use actuarial_math::product::{Counterpart, ItemDirection, ProjectionItem};
    specs
        .iter()
        .map(|&(name, ch_type, nullable, unit_basis)| {
            let accounting = if include_accounting {
                ProjectionItem::ALL
                    .iter()
                    .filter(|it| it.source_field() == name)
                    .map(|&it| {
                        let direction = match it.direction() {
                            ItemDirection::Income => "income",
                            ItemDirection::Outgo => "outgo",
                            ItemDirection::Movement => "movement",
                        };
                        let counterpart = match it.default_counterpart() {
                            Counterpart::Cash => "cash",
                            Counterpart::PolicyLiability => "policy_liability",
                            Counterpart::PolicyLoan => "policy_loan",
                            Counterpart::DividendsApplied => "dividends_applied",
                        };
                        ColumnAccountingRef {
                            item: it.field_name().to_string(),
                            direction: direction.to_string(),
                            counterpart: counterpart.to_string(),
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            ClickhouseColumnContract {
                name: name.to_string(),
                ch_type: ch_type.to_string(),
                nullable,
                unit_basis,
                accounting,
            }
        })
        .collect()
}

impl ClickhouseBlockReserve {
    /// Export the structured column contract for `block_reserve_monthly`.
    pub fn column_contract() -> Vec<ClickhouseColumnContract> {
        use ColumnUnitBasis as U;
        let specs: &[(&str, &str, bool, ColumnUnitBasis)] = &[
            ("run_id", "UUID", false, U::Key),
            ("block_id", "LowCardinality(String)", false, U::Key),
            ("month", "UInt32", false, U::Key),
            ("basis_name", "String", false, U::Key),
            ("reserve", "Float64", false, U::Pool),
            ("source", "String", false, U::Key),
            ("release", "Float64", false, U::Pool),
            ("accrual", "Float64", false, U::Pool),
            ("true_up", "Float64", false, U::Pool),
            ("model_tier", "String", false, U::Key),
        ];
        build_column_contracts(specs, false)
    }
}

/// Return the authoritative writer-side ClickHouse table column contracts (`#854`).
pub fn clickhouse_table_contracts() -> ClickhouseTableContracts {
    ClickhouseTableContracts {
        policy_monthly_period: ClickhouseMonthlyPeriod::column_contract(),
        block_reserve_monthly: ClickhouseBlockReserve::column_contract(),
    }
}

/// Build one `block_liability_monthly` row from a `MonthlyBlockResult`. Pure
/// (no I/O) so it is unit-testable without ClickHouse.
///
/// `policy_count` is saturating-cast `usize → u32`; realistic block sizes never
/// approach `u32::MAX`, but the cast must never silently wrap.
pub fn build_block_liability_row(
    run_id: Uuid,
    block_id: &str,
    result: &crate::alm::MonthlyBlockResult,
) -> ClickhouseBlockLiability {
    let cf = &result.cash_flows;
    ClickhouseBlockLiability {
        run_id,
        block_id: block_id.to_string(),
        month: result.month,
        total_premium: cf.premiums_received,
        total_death_claims: cf.death_claims_paid,
        total_surrender_benefits: cf.surrender_benefits_paid,
        total_maturity_benefits: cf.maturity_benefits_paid,
        total_expenses: cf.expenses_paid,
        total_policy_charges: cf.policy_charges_deducted,
        acquisition_expense: cf.acquisition_expense,
        maintenance_expense: cf.maintenance_expense,
        net_cash_flow: cf.net_cash_flow,
        total_account_value: result.total_account_value,
        total_policy_loans: result.total_policy_loans,
        inforce: result.total_eom_inforce,
        policy_count: u32::try_from(result.policy_count).unwrap_or(u32::MAX),
        credited_rate: result.credited_rate,
        earned_rate: result.earned_rate,
        net_spread: result.net_spread(),
    }
}

/// Build the per-basis `block_reserve_monthly` rows for one block-month. One
/// row per `total_reserves` entry; an empty map yields an empty `Vec` (no row,
/// NOT a zero). Sorted by basis name for deterministic output.
pub fn build_block_reserve_rows(
    run_id: Uuid,
    block_id: &str,
    month: u32,
    total_reserves: &std::collections::HashMap<String, f64>,
    movements: &std::collections::HashMap<String, crate::alm::ReserveMovement>,
) -> Vec<ClickhouseBlockReserve> {
    let mut rows: Vec<ClickhouseBlockReserve> = total_reserves
        .iter()
        .map(|(basis_name, &reserve)| {
            let mv = movements.get(basis_name);
            ClickhouseBlockReserve {
                run_id,
                block_id: block_id.to_string(),
                month,
                basis_name: basis_name.clone(),
                reserve,
                source: mv
                    .map(|m| m.source().to_string())
                    .unwrap_or_else(|| "struck".to_string()),
                release: mv.map_or(0.0, |m| m.release),
                accrual: mv.map_or(0.0, |m| m.accrual),
                true_up: mv.map_or(0.0, |m| m.true_up),
                model_tier: mv
                    .map(|m| m.model_tier.as_str().to_string())
                    .unwrap_or_else(|| "full_engine".to_string()),
            }
        })
        .collect();
    rows.sort_by(|a, b| a.basis_name.cmp(&b.basis_name));
    rows
}

// -- Scenario-based reserve (CALM / SBA, post-process) ------------------------

/// One row of `block_scenario_reserve` — a computed scenario-based reserve
/// (CALM / Bermuda SBA) at one valuation month for one block.
///
/// Post-process output: the reserve is the PV of the block's net liability
/// cash-flow tail at the binding prescribed scenario's net earned rate. A
/// *candidate*, not necessarily the binding reserve. `truncated = 1` flags that
/// the projection horizon did not reach liability runoff (the PV is truncated).
#[derive(Debug, Clone, Row, Serialize, Deserialize, PartialEq)]
pub struct ClickhouseBlockScenarioReserve {
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: Uuid,
    pub block_id: String,
    /// Valuation month (the firing date the reserve is computed as-of).
    pub valuation_month: u32,
    /// Configured output name (e.g. "sba_bel", "calm_adjustment").
    pub name: String,
    /// The reported value per the consumption mode (level, or additive top-up).
    pub reserve_value: f64,
    /// `report_only` | `adjustment_top_up`.
    pub consumption_mode: String,
    /// Label of the prescribed scenario that maximised the PV (empty if the
    /// binding scenario carried no label).
    pub binding_scenario: String,
    /// Formula reserve netted against (0.0 for `report_only`).
    pub r_base: f64,
    /// 1 when the projection did not reach liability runoff (PV truncated).
    pub truncated: u8,
}

/// Fraction of the peak block outflow below which a final-month outflow is
/// treated as "ran off" (no truncation). 0.1% of peak.
const SCENARIO_RUNOFF_EPS_FRAC: f64 = 0.001;

/// Build the post-process `block_scenario_reserve` rows from the per-block
/// month results and the per-block configuration. Pure (no I/O) so it is
/// unit-testable without ClickHouse.
///
/// For each configured block found in `block_results`, the net liability
/// outflow series is `L_t = −cash_flows.net_cash_flow` (the carrier-signed net
/// cash flow negated to a liability outflow). For each configured reserve and
/// each valuation month `M` (skipping months past the projection horizon), the
/// reserve is `compute_at(L[M..end], R_base(M))`, where `R_base(M)` is the
/// `net_against` formula reserve at `M` for `adjustment_top_up` (0 otherwise).
/// Rows are sorted by `(block_id, valuation_month, name)` for determinism.
pub fn build_block_scenario_reserve_rows(
    run_id: Uuid,
    block_results: &std::collections::HashMap<String, Vec<crate::alm::MonthlyBlockResult>>,
    config: &std::collections::HashMap<String, Vec<crate::alm::ScenarioBasedReserve>>,
) -> Vec<ClickhouseBlockScenarioReserve> {
    use crate::alm::ConsumptionMode;

    let mut rows = Vec::new();
    for (block_id, specs) in config {
        let Some(months) = block_results.get(block_id) else {
            continue; // block configured but absent from results — skip
        };
        // L_t = liability outflow = −net_cash_flow (carrier-signed).
        let net_cf: Vec<f64> = months.iter().map(|m| -m.cash_flows.net_cash_flow).collect();
        if net_cf.is_empty() {
            continue;
        }
        // Truncation: the last projected outflow is non-trivial relative to the
        // peak ⇒ the liability has not run off within the horizon.
        let peak = net_cf.iter().fold(0.0_f64, |a, &x| a.max(x.abs()));
        let last = net_cf.last().copied().unwrap_or(0.0);
        let truncated = (peak > 0.0 && last.abs() > SCENARIO_RUNOFF_EPS_FRAC * peak) as u8;

        for spec in specs {
            for &m in &spec.valuation_months {
                let mi = m as usize;
                if mi >= net_cf.len() {
                    continue; // valuation month past horizon — skip (REQ-022)
                }
                let r_base = match &spec.consumption {
                    ConsumptionMode::AdjustmentTopUp { net_against, .. } => months[mi]
                        .total_reserves
                        .get(net_against)
                        .copied()
                        .unwrap_or(0.0),
                    ConsumptionMode::ReportOnly => 0.0,
                };
                let (value, binding) = spec.compute_at(&net_cf[mi..], r_base);
                rows.push(ClickhouseBlockScenarioReserve {
                    run_id,
                    block_id: block_id.clone(),
                    valuation_month: m,
                    name: spec.name.clone(),
                    reserve_value: value,
                    consumption_mode: spec.consumption.mode_label().to_string(),
                    binding_scenario: binding.unwrap_or_default(),
                    r_base,
                    truncated,
                });
            }
        }
    }
    rows.sort_by(|a, b| {
        a.block_id
            .cmp(&b.block_id)
            .then(a.valuation_month.cmp(&b.valuation_month))
            .then_with(|| a.name.cmp(&b.name))
    });
    rows
}

// -- Tracestore row struct (Slice 4) -----------------------------------------

/// A per-row value in the `policy_calculation_trace` ClickHouse table
/// (migration 07). Stores one row per (run_id, engine_version, policy_id,
/// month, field, basis, phase) tuple.
///
/// No formula, inputs, or note columns -- those live in the formula catalog
/// at `data/calculation_formulas/{engine_version}/catalog.toml`.
///
/// `insert_trace_values` accepts a `&[ClickhouseTraceValue]` slice and is fed
/// incrementally by `StreamingSender` so full-run trace dumps do not
/// materialise in heap memory at once.
#[derive(Debug, Clone, Row, Serialize, Deserialize, PartialEq)]
pub struct ClickhouseTraceValue {
    /// UUID of the projection run. Matches `run_id` in all other tracestore
    /// tables.
    #[serde(with = "clickhouse::serde::uuid")]
    pub run_id: Uuid,
    /// Full git SHA (or dirty-suffixed variant) from
    /// `BuildInfo::engine_version_key()`. Links this row to the formula
    /// catalog.
    pub engine_version: String,
    /// Policy identifier. Empty for block-scoped records -- those are
    /// filtered out before reaching the ClickHouse writer (design.md
    /// carry-over question 2 / `ClickhouseTraceValue::from_record`).
    pub policy_id: String,
    /// ALM month index (0-based).
    pub month: u32,
    /// `CalculationRecord.field` name (e.g. "coi_charge").
    pub field: String,
    /// `ProjectionBasis` variant name: "Current" or "Guaranteed".
    pub basis: String,
    /// `CyclePhase` variant name (e.g. "DeductCoi", "State").
    pub phase: String,
    /// The numeric value computed at (policy, month, field, basis, phase).
    pub value: f64,
}

impl ClickhouseTraceValue {
    /// Build a row from a `CalculationRecord` and run context.
    ///
    /// Returns `None` for block-scoped and holding-scoped records
    /// (those with an empty `policy_id`). Block/holding records are
    /// already captured in `block_asset_monthly` (Slice 3) and must
    /// not be duplicated here -- see design.md carry-over question 2.
    pub fn from_record(
        run_id: Uuid,
        engine_version: &str,
        record: &actuarial_math::trace::record::CalculationRecord,
    ) -> Option<Self> {
        if record.policy_id.is_empty() {
            return None;
        }
        Some(Self {
            run_id,
            engine_version: engine_version.to_string(),
            policy_id: record.policy_id.clone(),
            month: record.month,
            field: record.field.clone(),
            basis: record.basis.as_str().to_string(),
            phase: record.phase.as_str().to_string(),
            value: record.value,
        })
    }

    /// Consuming variant of [`Self::from_record`] that moves `policy_id` and
    /// `field` out of `record` with zero clones.
    pub fn from_record_owned(
        run_id: Uuid,
        engine_version: &str,
        record: actuarial_math::trace::record::CalculationRecord,
    ) -> Option<Self> {
        if record.policy_id.is_empty() {
            return None;
        }
        Some(Self {
            run_id,
            engine_version: engine_version.to_string(),
            policy_id: record.policy_id,
            month: record.month,
            field: record.field,
            basis: record.basis.as_str().to_string(),
            phase: record.phase.as_str().to_string(),
            value: record.value,
        })
    }
}

/// Build `policy_calculation_trace` rows from a `TraceCollector` map slice.
///
/// Filters out block- and holding-scoped records (records with an empty
/// `policy_id`). Returns a `Vec` whose slice (`&rows`) is passed to
/// `insert_trace_values` (or enqueued via `StreamingSender`).
pub fn build_trace_value_rows(
    run_id: Uuid,
    engine_version: &str,
    records_map: &std::collections::HashMap<
        String,
        Vec<actuarial_math::trace::record::CalculationRecord>,
    >,
) -> Vec<ClickhouseTraceValue> {
    let total: usize = records_map.values().map(Vec::len).sum();
    let mut rows = Vec::with_capacity(total);
    for records in records_map.values() {
        for r in records {
            if let Some(row) = ClickhouseTraceValue::from_record(run_id, engine_version, r) {
                rows.push(row);
            }
        }
    }
    rows
}

/// Build `policy_calculation_trace` rows from a flat owned `Vec<CalculationRecord>`,
/// moving `policy_id` and `field` without cloning and pre-sizing the output buffer.
pub fn build_trace_value_rows_from_vec(
    run_id: Uuid,
    engine_version: &str,
    records: Vec<actuarial_math::trace::record::CalculationRecord>,
) -> Vec<ClickhouseTraceValue> {
    let mut rows = Vec::with_capacity(records.len());
    for r in records {
        if let Some(row) = ClickhouseTraceValue::from_record_owned(run_id, engine_version, r) {
            rows.push(row);
        }
    }
    rows
}

#[async_trait]
pub trait ClickhouseClient {
    async fn insert_projection_run(&self, run: &ProjectionRun) -> Result<(), InsuranceCoreError>;

    async fn insert_projection_transactions(
        &self,
        transactions: &[ClickhouseTransaction],
    ) -> Result<(), InsuranceCoreError>;

    async fn insert_snapshots(
        &self,
        snapshots: &[ClickhouseSnapshot],
    ) -> Result<(), InsuranceCoreError>;

    async fn insert_direction_changes(
        &self,
        changes: &[ClickhouseDirectionChange],
    ) -> Result<(), InsuranceCoreError>;

    async fn insert_block_diagnostics(
        &self,
        rows: &[ClickhouseBlockDiagnosticCount],
    ) -> Result<(), InsuranceCoreError>;

    async fn insert_monthly_periods(
        &self,
        rows: &[ClickhouseMonthlyPeriod],
    ) -> Result<(), InsuranceCoreError>;

    async fn insert_reserve_components(
        &self,
        rows: &[ClickhouseReserveComponent],
    ) -> Result<(), InsuranceCoreError>;

    async fn insert_block_asset_monthly(
        &self,
        rows: &[ClickhouseBlockAsset],
    ) -> Result<(), InsuranceCoreError>;

    /// Insert all-policy block liability roll-up rows into
    /// `block_liability_monthly` (migration 14).
    async fn insert_block_liability_monthly(
        &self,
        rows: &[ClickhouseBlockLiability],
    ) -> Result<(), InsuranceCoreError>;

    /// Insert per-basis block reserve rows into `block_reserve_monthly`
    /// (migration 14).
    async fn insert_block_reserve_monthly(
        &self,
        rows: &[ClickhouseBlockReserve],
    ) -> Result<(), InsuranceCoreError>;

    /// Insert computed scenario-based reserve rows into `block_scenario_reserve`
    /// (migration 16).
    async fn insert_block_scenario_reserve(
        &self,
        rows: &[ClickhouseBlockScenarioReserve],
    ) -> Result<(), InsuranceCoreError>;

    /// Insert narrow value-only Stage-2 trace rows into
    /// `policy_calculation_trace` (migration 07).
    ///
    /// Accepts `&[ClickhouseTraceValue]` matching the other tracestore
    /// writers so `StreamingSender` retries borrow the coalesced batch in place
    /// with zero attempt-1 clones.
    ///
    /// Non-fatal: callers log a warning and continue per WRITE-4.
    async fn insert_trace_values(
        &self,
        rows: &[ClickhouseTraceValue],
    ) -> Result<(), InsuranceCoreError>;
}

#[derive(Debug, Clone)]
pub struct ClickhouseConfig {
    pub url: String,
    pub database: String,
    pub username: String,
    pub password: String,
}

impl ClickhouseConfig {
    /// Load configuration from environment variables
    pub fn from_env() -> Result<Self, InsuranceCoreError> {
        dotenvy::dotenv().ok(); // Load .env file if present (mirrors DatabaseConfig::from_env)
        Ok(Self {
            url: env::var("CLICKHOUSE_URL").unwrap_or_else(|_| "http://localhost:8123".to_string()),
            database: env::var("CLICKHOUSE_DATABASE").unwrap_or_else(|_| "projections".to_string()),
            username: env::var("CLICKHOUSE_USERNAME").unwrap_or_else(|_| "rips".to_string()),
            password: env_password_or_dev_fallback("CLICKHOUSE_PASSWORD", "rips_test"),
        })
    }

    /// Load configuration using an injected variable lookup closure (for test harnesses
    /// and unit tests without mutating process environment variables).
    pub fn from_vars<F>(get_var: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        Self {
            url: get_var("CLICKHOUSE_URL")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "http://localhost:8123".to_string()),
            database: get_var("CLICKHOUSE_DATABASE")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "projections".to_string()),
            username: get_var("CLICKHOUSE_USERNAME")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "rips".to_string()),
            password: get_var("CLICKHOUSE_PASSWORD").unwrap_or_else(|| "rips_test".to_string()),
        }
    }

    /// Build a connection URL with database
    pub fn connection_url(&self) -> String {
        format!("{}/{}", self.url.trim_end_matches('/'), self.database)
    }
}

impl Default for ClickhouseConfig {
    fn default() -> Self {
        Self {
            url: "http://localhost:8123".to_string(),
            database: "projections".to_string(),
            username: "default".to_string(),
            password: String::new(),
        }
    }
}

pub struct ClickhouseClientImpl {
    client: Client,
    config: ClickhouseConfig,
}

impl ClickhouseClientImpl {
    pub fn new(url: &str, user: &str, password: &str) -> Self {
        Self::from_config(ClickhouseConfig {
            url: url.to_string(),
            database: "projections".to_string(),
            username: user.to_string(),
            password: password.to_string(),
        })
    }

    /// Create a client bound to an explicit [`ClickhouseConfig`] (including custom
    /// isolated test databases).
    pub fn from_config(config: ClickhouseConfig) -> Self {
        let client = Client::default()
            .with_url(&config.url)
            .with_user(&config.username)
            .with_password(&config.password)
            .with_database(&config.database)
            // The legacy transactions ledger partitions by
            // (toYYYYMM(projection_date), run_id), so a long-horizon run's
            // single insert spans one partition per projection month — an
            // 840-month (70-year) run exceeds the server default of 100.
            // Raised until the ledger is repartitioned to run_id like the
            // newer tables (migrations 05+).
            .with_setting("max_partitions_per_insert_block", "1200")
            // The crate decodes only LZ4 blocks; ClickHouse 26.x defaults
            // to ZSTD. Ask for LZ4 rather than rely on the server default.
            .with_setting("network_compression_method", "lz4");
        Self { client, config }
    }

    /// Create a new client from environment configuration
    pub async fn from_env() -> Result<Self, InsuranceCoreError> {
        let config = ClickhouseConfig::from_env()?;
        Ok(Self::from_config(config))
    }

    /// Get the configuration
    pub fn config(&self) -> &ClickhouseConfig {
        &self.config
    }

    /// Expose the raw `clickhouse::Client` for use in integration tests
    /// and other callers that need to issue ad-hoc queries or DDL outside
    /// the typed writer methods. Production code should prefer the typed
    /// methods on the `ClickhouseClient` trait.
    pub fn raw_client(&self) -> &Client {
        &self.client
    }

    /// Verify the server is actually reachable.
    ///
    /// `from_env` only builds a client — it performs no I/O, so a wrong or
    /// unreachable `CLICKHOUSE_URL` stays undetected until the first real write.
    /// For a projection that means discovering it after the compute is done: a
    /// run once generated 2,928 transactions and 19,620 journal entries before
    /// finding it had nowhere to put them.
    ///
    /// Call this before committing to expensive work.
    pub async fn health_check(&self) -> Result<(), InsuranceCoreError> {
        self.client
            .query("SELECT 1")
            .execute()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))
    }

    /// Delete all projection transactions for a given run ID.
    pub async fn delete_projection_transactions_by_run(
        &self,
        run_id: Uuid,
    ) -> Result<(), InsuranceCoreError> {
        let query = format!(
            "ALTER TABLE projection_transactions DELETE WHERE projection_run_id = '{}'",
            run_id
        );
        self.client
            .query(&query)
            .execute()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;
        Ok(())
    }
}

/// Maximum rows sent in a single ClickHouse HTTP `INSERT` request.
/// Caps per-POST payload size so large monthly batches do not exhaust
/// ClickHouse `max_memory_usage` or hit HTTP timeouts.
const MAX_INSERT_CHUNK_ROWS: usize = 200_000;

impl ClickhouseClientImpl {
    async fn insert_chunked<T>(
        &self,
        table: &str,
        rows: &[T],
        trace_progress: bool,
    ) -> Result<(), InsuranceCoreError>
    where
        T: clickhouse::RowWrite + Serialize + Sync,
        for<'a> T: clickhouse::Row<Value<'a> = T>,
    {
        if rows.is_empty() {
            return Ok(());
        }
        let mut written = 0usize;
        for chunk in rows.chunks(MAX_INSERT_CHUNK_ROWS) {
            let mut inserter = self
                .client
                .insert::<T>(table)
                .await
                .map_err(|e| InsuranceCoreError::Database(e.into()))?;

            for row in chunk {
                inserter
                    .write(row)
                    .await
                    .map_err(|e| InsuranceCoreError::Database(e.into()))?;
                if trace_progress {
                    written += 1;
                    if written.is_multiple_of(100_000) {
                        tracing::trace!(
                            target: "tracestore",
                            chunk = written / 100_000,
                            rows = written,
                            "trace value rows written"
                        );
                    }
                }
            }

            inserter
                .end()
                .await
                .map_err(|e| InsuranceCoreError::Database(e.into()))?;
        }
        Ok(())
    }
}

#[async_trait]
impl ClickhouseClient for ClickhouseClientImpl {
    async fn insert_projection_run(&self, run: &ProjectionRun) -> Result<(), InsuranceCoreError> {
        #[derive(Row, Serialize, Deserialize)]
        struct ClickhouseProjectionRun {
            #[serde(with = "clickhouse::serde::uuid")]
            id: Uuid,
            #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
            run_started_at: DateTime<Utc>,
            #[serde(with = "clickhouse::serde::chrono::datetime64::millis::option")]
            run_completed_at: Option<DateTime<Utc>>,
            status: String,
            projection_parameters: String, // Store as String, convert from Value
            run_name: Option<String>,
            owner_id: String,
            description: Option<String>,
            #[serde(with = "clickhouse::serde::chrono::date")]
            projection_start_date: NaiveDate,
        }

        let ch_run = ClickhouseProjectionRun {
            id: run.id,
            run_started_at: run.run_started_at,
            run_completed_at: run.run_completed_at,
            status: run.status.clone(),
            projection_parameters: serde_json::to_string(&run.projection_parameters).map_err(
                |source| InsuranceCoreError::Serialization {
                    what: "projection_parameters".to_string(),
                    source,
                },
            )?,
            run_name: run.run_name.clone(),
            owner_id: run.owner_id.clone(),
            description: run.description.clone(),
            projection_start_date: run.projection_start_date,
        };

        let mut inserter = self
            .client
            .insert::<ClickhouseProjectionRun>("projection_runs_metadata")
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;
        inserter
            .write(&ch_run)
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;
        inserter
            .end()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        Ok(())
    }

    async fn insert_projection_transactions(
        &self,
        transactions: &[ClickhouseTransaction],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("projection_transactions", transactions, false)
            .await
    }

    async fn insert_snapshots(
        &self,
        snapshots: &[ClickhouseSnapshot],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("policy_snapshots", snapshots, false)
            .await
    }

    async fn insert_direction_changes(
        &self,
        changes: &[ClickhouseDirectionChange],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("direction_changes", changes, false)
            .await
    }

    async fn insert_block_diagnostics(
        &self,
        rows: &[ClickhouseBlockDiagnosticCount],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("block_diagnostic_counts", rows, false)
            .await
    }

    /// Insert per-policy per-month flat rows into `policy_monthly_period`.
    ///
    /// Per OBSERVE-1/2/3: callers should log before and after invoking this
    /// method (done in `projection.rs`). Non-fatal on failure — the run
    /// continues and logs a warning.
    async fn insert_monthly_periods(
        &self,
        rows: &[ClickhouseMonthlyPeriod],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("policy_monthly_period", rows, false)
            .await
    }

    /// Insert per-policy per-basis reserve component rows into `policy_reserve_breakdown`.
    ///
    /// Handles two row types:
    /// - Per-basis totals (`component = "total"`) from `MonthlyPeriod.reserves`
    /// - CG waterfall detail (`basis_name = "cg_detail"`) from `MonthlyPeriod.cg_detail`
    ///
    /// Non-fatal on failure — callers log the error and continue per WRITE-4.
    async fn insert_reserve_components(
        &self,
        rows: &[ClickhouseReserveComponent],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("policy_reserve_breakdown", rows, false)
            .await
    }

    async fn insert_block_asset_monthly(
        &self,
        rows: &[ClickhouseBlockAsset],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("block_asset_monthly", rows, false)
            .await
    }

    async fn insert_block_liability_monthly(
        &self,
        rows: &[ClickhouseBlockLiability],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("block_liability_monthly", rows, false)
            .await
    }

    async fn insert_block_reserve_monthly(
        &self,
        rows: &[ClickhouseBlockReserve],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("block_reserve_monthly", rows, false)
            .await
    }

    async fn insert_block_scenario_reserve(
        &self,
        rows: &[ClickhouseBlockScenarioReserve],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("block_scenario_reserve", rows, false)
            .await
    }

    /// Insert narrow value-only trace rows into `policy_calculation_trace`
    /// (migration 07).
    ///
    /// Accepts `&[ClickhouseTraceValue]` and streams rows in bounded chunks
    /// without cloning the slice. Returns immediately without opening an HTTP
    /// stream when `rows` is empty.
    async fn insert_trace_values(
        &self,
        rows: &[ClickhouseTraceValue],
    ) -> Result<(), InsuranceCoreError> {
        self.insert_chunked("policy_calculation_trace", rows, true)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flexible_engine::output::MonthlyPeriod;
    use std::collections::HashMap;

    /// The crate decodes only LZ4 blocks. ClickHouse 26.x defaults
    /// `network_compression_method` to ZSTD, which failed every query with
    /// "decompression error: incorrect magic number" (2026-11-02).
    #[tokio::test]
    async fn both_constructors_ask_for_lz4_blocks() {
        let built = ClickhouseClientImpl::new("http://localhost:8123", "rips", "x");
        let from_env = ClickhouseClientImpl::from_env().await.unwrap();
        for client in [&built, &from_env] {
            assert_eq!(
                client
                    .raw_client()
                    .get_setting("network_compression_method"),
                Some("lz4")
            );
        }
    }

    #[test]
    fn test_account_type_from_str_all_variants() {
        assert_eq!(
            ClickhouseTransaction::account_type_from_str("Asset"),
            Some(1)
        );
        assert_eq!(
            ClickhouseTransaction::account_type_from_str("Liability"),
            Some(2)
        );
        assert_eq!(
            ClickhouseTransaction::account_type_from_str("Equity"),
            Some(3)
        );
        assert_eq!(
            ClickhouseTransaction::account_type_from_str("Revenue"),
            Some(4)
        );
        assert_eq!(
            ClickhouseTransaction::account_type_from_str("Expense"),
            Some(5)
        );
    }

    #[test]
    fn test_account_type_from_str_unknown() {
        assert_eq!(ClickhouseTransaction::account_type_from_str("asset"), None);
        assert_eq!(ClickhouseTransaction::account_type_from_str(""), None);
        assert_eq!(
            ClickhouseTransaction::account_type_from_str("Unknown"),
            None
        );
    }

    #[test]
    fn test_decimal128_from_f64() {
        assert_eq!(
            ClickhouseTransaction::decimal128_from_f64(1.0),
            Some(10_000)
        );
        assert_eq!(ClickhouseTransaction::decimal128_from_f64(0.0), Some(0));
        assert_eq!(
            ClickhouseTransaction::decimal128_from_f64(1000.5),
            Some(10_005_000)
        );
        assert_eq!(
            ClickhouseTransaction::decimal128_from_f64(-1.0),
            Some(-10_000)
        );

        // REQ-203: round, don't truncate — both signs, at the 4th decimal.
        assert_eq!(ClickhouseTransaction::decimal128_from_f64(0.00009), Some(1));
        assert_eq!(
            ClickhouseTransaction::decimal128_from_f64(-0.00009),
            Some(-1)
        );
        assert_eq!(
            ClickhouseTransaction::decimal128_from_f64(1.99995),
            Some(20_000)
        );
        assert_eq!(
            ClickhouseTransaction::decimal128_from_f64(123.456_789),
            Some(1_234_568)
        );

        // Non-finite and Decimal128(4)-overflowing amounts return None (never 0 or i128::MAX).
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e34,
            -1e34,
            1e308,
            -1e308,
        ] {
            assert_eq!(
                ClickhouseTransaction::decimal128_from_f64(bad),
                None,
                "expected None for {bad}"
            );
        }
    }

    // ── ClickhouseDirectionChange::from_change ──────────────────────
    //
    // Each variant of `DirectionChange` has a documented mapping to
    // (category, prev_value, new_value, extras). The tests below pin that
    // contract so a future variant addition or rename can't silently shift
    // what the analyzer sees.

    use crate::alm::DirectionChange;

    #[test]
    fn from_change_reserve_jump() {
        let run_id = uuid::Uuid::nil();
        let change = DirectionChange::UnexpectedReserveJump {
            block_id: "BLK1".into(),
            month: 12,
            basis_name: "statutory".into(),
            expected: 1_000_000.0,
            actual: 1_300_000.0,
            percentage_change: 0.30,
        };
        let row = ClickhouseDirectionChange::from_change(run_id, &change);

        assert_eq!(row.kind, "reserve_jump");
        assert_eq!(row.block_id, "BLK1");
        assert_eq!(row.month, 12);
        assert_eq!(row.percentage_change, 0.30);
        assert_eq!(row.prev_value, Some(1_000_000.0));
        assert_eq!(row.new_value, Some(1_300_000.0));
        assert_eq!(row.category.as_deref(), Some("statutory"));
        assert_eq!(row.extras, "{}");
    }

    #[test]
    fn from_change_av_collapse() {
        let row = ClickhouseDirectionChange::from_change(
            uuid::Uuid::nil(),
            &DirectionChange::AccountValueCollapse {
                block_id: "BLK2".into(),
                month: 24,
                prev_av: 5_000_000.0,
                new_av: 1_000_000.0,
                percentage_change: 0.80,
            },
        );

        assert_eq!(row.kind, "av_collapse");
        assert_eq!(row.prev_value, Some(5_000_000.0));
        assert_eq!(row.new_value, Some(1_000_000.0));
        assert_eq!(row.category, None);
        assert_eq!(row.extras, "{}");
    }

    #[test]
    fn from_change_earned_rate_swing() {
        let row = ClickhouseDirectionChange::from_change(
            uuid::Uuid::nil(),
            &DirectionChange::EarnedRateSwing {
                block_id: "BLK3".into(),
                month: 36,
                prev_rate: 0.045,
                new_rate: 0.062,
                percentage_change: 0.378,
            },
        );

        assert_eq!(row.kind, "earned_rate_swing");
        assert_eq!(row.prev_value, Some(0.045));
        assert_eq!(row.new_value, Some(0.062));
        assert_eq!(row.category, None);
    }

    #[test]
    fn from_change_premium_shift() {
        let row = ClickhouseDirectionChange::from_change(
            uuid::Uuid::nil(),
            &DirectionChange::MassivePremiumShift {
                block_id: "BLK4".into(),
                month: 1,
                prev_premium: 100_000.0,
                new_premium: 25_000.0,
                percentage_change: 0.75,
            },
        );

        assert_eq!(row.kind, "premium_shift");
        assert_eq!(row.prev_value, Some(100_000.0));
        assert_eq!(row.new_value, Some(25_000.0));
        assert_eq!(row.category, None);
    }

    #[test]
    fn from_change_assumption_fallback_uses_extras_json() {
        let row = ClickhouseDirectionChange::from_change(
            uuid::Uuid::nil(),
            &DirectionChange::AssumptionFallbackTriggered {
                block_id: "BLK5".into(),
                policy_id: "POL_42".into(),
                original: "experience_2024".into(),
                fallback: "industry_2017_cso".into(),
                reason: "no credibility".into(),
            },
        );

        assert_eq!(row.kind, "assumption_fallback");
        assert_eq!(row.prev_value, None);
        assert_eq!(row.new_value, None);
        assert_eq!(row.category.as_deref(), Some("POL_42"));

        // Round-trip the extras JSON to verify shape rather than relying on
        // the exact serializer ordering of serde_json::json!.
        let parsed: serde_json::Value =
            serde_json::from_str(&row.extras).expect("extras must be valid JSON");
        assert_eq!(parsed["original"], "experience_2024");
        assert_eq!(parsed["fallback"], "industry_2017_cso");
        assert_eq!(parsed["reason"], "no credibility");
    }

    // ── ClickhouseBlockDiagnosticCount::aggregate tests ──────────────

    fn diag(
        sev: crate::diagnostics::Severity,
        cat: crate::diagnostics::DiagnosticCategory,
        block: &str,
        policy: Option<&str>,
        month: u32,
    ) -> crate::diagnostics::Diagnostic {
        let ctx = crate::diagnostics::DiagnosticContext {
            block_id: Some(block.to_string()),
            policy_id: policy.map(|s| s.to_string()),
            month: Some(month),
            ..Default::default()
        };
        crate::diagnostics::Diagnostic {
            severity: sev,
            category: cat,
            context: ctx,
            message: String::new(),
        }
    }

    #[test]
    fn aggregate_groups_by_block_month_category() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        let run_id = uuid::Uuid::nil();

        // Two different (block, month, category) tuples — should
        // produce 2 rows.
        let diagnostics = vec![
            diag(
                Severity::Warning,
                DiagnosticCategory::NegativeAccountValue,
                "BLK_A",
                Some("P1"),
                12,
            ),
            diag(
                Severity::Warning,
                DiagnosticCategory::NegativeAccountValue,
                "BLK_A",
                Some("P2"),
                12,
            ),
            diag(
                Severity::Error,
                DiagnosticCategory::PolicyStepFailed,
                "BLK_A",
                Some("P1"),
                3,
            ),
        ];
        let rows = ClickhouseBlockDiagnosticCount::aggregate(run_id, &diagnostics);
        assert_eq!(rows.len(), 2, "two distinct (block, month, cat) tuples");

        // Rows are returned in (block_id, month, category) order — so
        // BLK_A/3/PolicyStepFailed comes before BLK_A/12/NegativeAccountValue.
        let r0 = &rows[0];
        assert_eq!(r0.month, 3);
        assert_eq!(r0.category, "PolicyStepFailed");
        assert_eq!(r0.count, 1);

        let r1 = &rows[1];
        assert_eq!(r1.block_id, "BLK_A");
        assert_eq!(r1.month, 12);
        assert_eq!(r1.category, "NegativeAccountValue");
        assert_eq!(r1.count, 2);
        assert_eq!(r1.sample_policy_ids, "P1,P2");
    }

    #[test]
    fn aggregate_picks_highest_severity_in_group() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        // Same (block, month, category), three diagnostics at different
        // severities. The aggregated row should record the highest
        // (Critical > Error > Warning > Info).
        let diagnostics = vec![
            diag(
                Severity::Warning,
                DiagnosticCategory::NegativeAccountValue,
                "BLK_X",
                Some("P1"),
                7,
            ),
            diag(
                Severity::Critical,
                DiagnosticCategory::NegativeAccountValue,
                "BLK_X",
                Some("P2"),
                7,
            ),
            diag(
                Severity::Error,
                DiagnosticCategory::NegativeAccountValue,
                "BLK_X",
                Some("P3"),
                7,
            ),
        ];
        let rows = ClickhouseBlockDiagnosticCount::aggregate(uuid::Uuid::nil(), &diagnostics);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].severity, "CRITICAL");
        assert_eq!(rows[0].count, 3);
    }

    #[test]
    fn aggregate_caps_sample_policy_ids_at_five() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        // Eight distinct policy ids hitting the same (block, month,
        // category). sample_policy_ids should carry the FIRST five only.
        let diagnostics: Vec<_> = (0..8)
            .map(|i| {
                let pid = format!("P{}", i);
                diag(
                    Severity::Warning,
                    DiagnosticCategory::NegativeAccountValue,
                    "BLK_Y",
                    Some(&pid),
                    1,
                )
            })
            .collect();
        let rows = ClickhouseBlockDiagnosticCount::aggregate(uuid::Uuid::nil(), &diagnostics);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 8);
        assert_eq!(rows[0].sample_policy_ids, "P0,P1,P2,P3,P4");
    }

    #[test]
    fn aggregate_skips_non_persistable_categories() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        // DirectionChange is excluded (rides its own table).
        // ValidationFailed / MissingProductKey are run-/startup-level
        // and don't fit the (block, month, cat) natural key.
        let diagnostics = vec![
            diag(
                Severity::Warning,
                DiagnosticCategory::DirectionChange,
                "BLK_A",
                None,
                1,
            ),
            diag(
                Severity::Error,
                DiagnosticCategory::ValidationFailed,
                "BLK_A",
                None,
                1,
            ),
            diag(
                Severity::Error,
                DiagnosticCategory::MissingProductKey,
                "BLK_A",
                None,
                1,
            ),
        ];
        let rows = ClickhouseBlockDiagnosticCount::aggregate(uuid::Uuid::nil(), &diagnostics);
        assert!(
            rows.is_empty(),
            "no persistable categories present; got rows {rows:?}"
        );
    }

    #[test]
    fn aggregate_persists_nlg_failure_and_tax7702_violation() {
        // Confirm the two newly-added DiagnosticCategory variants ride
        // the persistence path. Pre-fix, persistable_category() would
        // have rejected them and the aggregator would return zero rows.
        use crate::diagnostics::{DiagnosticCategory, Severity};
        let diagnostics = vec![
            diag(
                Severity::Warning,
                DiagnosticCategory::NlgFailure,
                "BLK_NLG",
                Some("P1"),
                24,
            ),
            diag(
                Severity::Warning,
                DiagnosticCategory::NlgFailure,
                "BLK_NLG",
                Some("P2"),
                24,
            ),
            diag(
                Severity::Warning,
                DiagnosticCategory::Tax7702Violation,
                "BLK_7702",
                Some("P3"),
                12,
            ),
        ];
        let rows = ClickhouseBlockDiagnosticCount::aggregate(uuid::Uuid::nil(), &diagnostics);
        assert_eq!(rows.len(), 2, "two distinct (block, month, cat) tuples");

        let nlg = rows
            .iter()
            .find(|r| r.category == "NlgFailure")
            .expect("NlgFailure row");
        assert_eq!(nlg.count, 2);
        assert_eq!(nlg.sample_policy_ids, "P1,P2");
        assert_eq!(nlg.severity, "WARN");

        let tax = rows
            .iter()
            .find(|r| r.category == "Tax7702Violation")
            .expect("Tax7702Violation row");
        assert_eq!(tax.count, 1);
        assert_eq!(tax.sample_policy_ids, "P3");
    }

    #[test]
    fn aggregate_persists_all_alm_degradation_categories() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        let categories = [
            (DiagnosticCategory::KernelFallback, "KernelFallback"),
            (
                DiagnosticCategory::LiquidationShortfall,
                "LiquidationShortfall",
            ),
            (DiagnosticCategory::AssumptionsMissing, "AssumptionsMissing"),
            (DiagnosticCategory::PolicyLeftTheBooks, "PolicyLeftTheBooks"),
            (
                DiagnosticCategory::CreditedRateStrategyMissing,
                "CreditedRateStrategyMissing",
            ),
            (DiagnosticCategory::AssetModelMissing, "AssetModelMissing"),
            (
                DiagnosticCategory::EffectiveDurationSkipped,
                "EffectiveDurationSkipped",
            ),
            (
                DiagnosticCategory::UnmappedCashFlowCategory,
                "UnmappedCashFlowCategory",
            ),
            (
                DiagnosticCategory::LapsePreventionCapBinding,
                "LapsePreventionCapBinding",
            ),
            (
                DiagnosticCategory::EndowmentNotAchievable,
                "EndowmentNotAchievable",
            ),
            (DiagnosticCategory::AdminValueMismatch, "AdminValueMismatch"),
            (
                DiagnosticCategory::LapseTableTailCarryForward,
                "LapseTableTailCarryForward",
            ),
        ];
        let diagnostics: Vec<_> = categories
            .iter()
            .enumerate()
            .map(|(i, &(cat, _))| {
                diag(
                    Severity::Warning,
                    cat,
                    "BLK_DEG",
                    Some("P_DEG"),
                    i as u32 + 1,
                )
            })
            .collect();
        let rows = ClickhouseBlockDiagnosticCount::aggregate(uuid::Uuid::nil(), &diagnostics);
        assert_eq!(
            rows.len(),
            categories.len(),
            "every degradation category must persist to block_diagnostic_counts"
        );
        for (_, name) in categories {
            let row = rows
                .iter()
                .find(|r| r.category == name)
                .unwrap_or_else(|| panic!("missing persisted row for {name}"));
            assert_eq!(row.count, 1);
            assert_eq!(row.severity, "WARN");
            assert_eq!(row.sample_policy_ids, "P_DEG");
        }
    }

    #[test]
    fn aggregate_skips_diagnostics_without_block_or_month() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        // Diagnostics without block_id or month can't be keyed under
        // (block, month, cat) and are silently dropped.
        let mut diagnostics = vec![
            diag(
                Severity::Warning,
                DiagnosticCategory::NegativeAccountValue,
                "BLK_A",
                Some("P1"),
                1,
            ),
            diag(
                Severity::Warning,
                DiagnosticCategory::NegativeAccountValue,
                "BLK_A",
                Some("P2"),
                1,
            ),
        ];
        // Add one with no block_id
        let mut no_block = diagnostics[0].clone();
        no_block.context.block_id = None;
        diagnostics.push(no_block);
        // Add one with no month
        let mut no_month = diagnostics[0].clone();
        no_month.context.month = None;
        diagnostics.push(no_month);

        let rows = ClickhouseBlockDiagnosticCount::aggregate(uuid::Uuid::nil(), &diagnostics);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].count, 2,
            "only the 2 well-keyed diagnostics counted"
        );
    }

    #[test]
    fn aggregate_with_monthly_dedups_keyed_blocks_without_dropping_unkeyed() {
        use crate::diagnostics::{
            DiagnosticCategory, MonthlyDiagnosticBucket, MonthlyDiagnosticCounts, Severity,
        };
        let diags = vec![
            diag(
                Severity::Warning,
                DiagnosticCategory::NlgFailure,
                "BLK_A",
                Some("P1"),
                1,
            ),
            diag(
                Severity::Warning,
                DiagnosticCategory::NlgFailure,
                "BLK_B",
                Some("P9"),
                1,
            ),
        ];
        let mut monthly = MonthlyDiagnosticCounts::new();
        monthly.insert(
            ("BLK_A".into(), 1, DiagnosticCategory::NlgFailure),
            MonthlyDiagnosticBucket {
                count: 4,
                severity: Severity::Warning,
                sample_policy_ids: vec!["P1".into(), "P2".into()],
            },
        );
        let rows = ClickhouseBlockDiagnosticCount::aggregate_with_monthly(
            uuid::Uuid::nil(),
            &diags,
            &monthly,
        );
        assert_eq!(rows.len(), 2);
        let blk_a = rows.iter().find(|r| r.block_id == "BLK_A").unwrap();
        let blk_b = rows.iter().find(|r| r.block_id == "BLK_B").unwrap();
        assert_eq!(blk_a.count, 4);
        assert_eq!(blk_a.sample_policy_ids, "P1,P2");
        assert_eq!(blk_b.count, 1);
    }

    // ── T-1.2: ClickhouseMonthlyPeriod serde round-trip ──────────────────
    #[test]
    fn clickhouse_monthly_period_serde_round_trip() {
        let run_id = Uuid::new_v4();
        let row = ClickhouseMonthlyPeriod {
            run_id,
            policy_id: "POL-001".to_string(),
            block_id: "BLK-A".to_string(),
            month: 12,
            bom_account_value: 100_000.0,
            bom_inforce: 1.0,
            premium: 1_200.0,
            coi_charge: 45.67,
            coi_charge_shortfall: 0.0,
            expense_charges: 10.0,
            expense_charges_shortfall: 0.0,
            uncollectable_charges: 0.0,
            uncollectable_charges_collected: 0.0,
            gmdb_fee: 10.0,
            glwb_fee: 10.0,
            glwb_payment: 10.0,
            gmab_fee: 10.0,
            gmmb_fee: 10.0,
            gmib_fee: 10.0,
            gmab_topup: 10.0,
            gmib_payment: 10.0,
            interest_credited: 350.0,
            death_benefit: 500_000.0,
            death_claims: 0.0,
            surrender_value: 95_000.0,
            surrender_benefits: 0.0,
            eom_account_value: 101_494.33,
            eom_inforce: 0.998,
            mortality_rate: 0.000234,
            lapse_rate: 0.012,
            av_released_at_death: 234.5,
            av_released_at_lapse: 1_140.0,
            av_released_at_maturity: 0.0,
            present_value: 1_100.0,
            nlg_active: 0,
            loan_balance: 0.0,
            loan_interest: 0.0,
            overloan: 0,
            maturity_benefit: 0.0,
            withdrawal_amount: 0.0,
            withdrawal_surrender_charge: 0.0,
            withdrawal_fee: 0.0,
            tax_7702_qualifies: 1,
            tax_7702_limit: 150_000.0,
            tax_7702_actual: 95_000.0,
            tax_7702_excess: 0.0,
            premium_refund: 0.0,
            premium_from_fund: 0.0,
            guaranteed_cash_value: 0.0,
            premium_to_fund: 0.0,
            uncollected_fund_charges: 0.0,
            dividend_paid_cash: 0.0,
            dividend_to_deposit: 0.0,
            dividend_to_pua: 0.0,
            dividend_to_oyt: 0.0,
            deposit_paid: 0.0,
            par_wl_dividend_cash_at_anniversary: 0.0,
            par_wl_dividend_at_death: 0.0,
            par_wl_dividend_at_maturity: 0.0,
            par_wl_dividend_to_premium_reduction: 0.0,
            par_wl_dividend_to_accumulate: 0.0,
            par_wl_deposit_paid_at_death: 0.0,
            par_wl_deposit_paid_at_lapse: 0.0,
            par_wl_deposit_paid_at_maturity: 0.0,
            par_wl_pua_face_bought: 0.0,
            par_wl_oyt_bought: 0.0,
            par_wl_interest_component: 0.0,
            par_wl_mortality_component: 0.0,
            par_wl_expense_component: 0.0,
            par_wl_interest_component_floored: 0.0,
            par_wl_mortality_component_floored: 0.0,
            par_wl_expense_component_floored: 0.0,
            par_wl_expected_expense: 0.0,
            par_wl_scale_interest_rate: 0.0,
            par_wl_scale_expense_per_unit: 0.0,
            par_wl_pua_face_in_force: 0.0,
            par_wl_pua_cash_value: 0.0,
            par_wl_oyt_in_force: 0.0,
            par_wl_reserve_pua: 0.0,
            par_wl_reserve_oyt: 0.0,
            par_wl_dividend_liability: 0.0,
            cvat_db_increase: 0.0,
            lapse_prevention_top_up: 0.0,
            acquisition_expense: 0.0,
            maintenance_expense: 0.0,
            lapse_prevention_gap: 0.0,
            premium_suspended_share: 0.0,
            expenses_by_category: Default::default(),
            commissions_by_category: Default::default(),
            loan_accrued_interest: 0.0,
            loan_advanced: 0.0,
            loan_capitalised_interest: 0.0,
            loan_loss: 0.0,
            loan_overloan_surrender_benefit: 0.0,
            loan_principal: 0.0,
            loan_released_at_death: 0.0,
            loan_released_at_maturity: 0.0,
            loan_released_at_surrender: 0.0,
            loan_repaid: 0.0,
            loan_target: 0.0,
            loan_value: 0.0,
        };
        let json = serde_json::to_string(&row).unwrap();
        let back: ClickhouseMonthlyPeriod = serde_json::from_str(&json).unwrap();
        assert_eq!(row, back);
    }

    // ── T-1.3: from_monthly_period preserves every field ─────────────────
    #[test]
    fn monthly_period_to_clickhouse_row_preserves_all_fields() {
        let run_id = Uuid::new_v4();
        let mut mp = MonthlyPeriod::new(7, 50_000.0, 0.99);
        mp.premium = 1_000.0;
        mp.coi_charge = 30.0;
        mp.expense_charges = 8.0;
        mp.interest_credited = 180.0;
        mp.death_benefit = 300_000.0;
        mp.death_claims = 6.0;
        mp.surrender_value = 48_000.0;
        mp.surrender_benefits = 0.0;
        mp.eom_account_value = 51_142.0;
        mp.eom_inforce = 0.989;
        mp.mortality_rate = 0.0003;
        mp.lapse_rate = 0.011;
        mp.av_released_at_death = 15.0;
        mp.av_released_at_lapse = 528.0;
        mp.present_value = 970.0;
        mp.nlg_active = true;
        mp.loan_balance = 5_000.0;
        mp.loan_interest = 25.0;
        mp.overloan = false;
        mp.maturity_benefit = 0.0;
        mp.withdrawal_amount = 500.0;
        mp.withdrawal_surrender_charge = 50.0;
        mp.withdrawal_fee = 5.0;
        mp.tax_7702_qualifies = true;
        mp.tax_7702_limit = 80_000.0;
        mp.tax_7702_actual = 48_000.0;
        mp.tax_7702_excess = 0.0;
        mp.premium_refund = 0.0;
        mp.cvat_db_increase = 0.0;
        mp.lapse_prevention_top_up = 42.5;

        let row = ClickhouseMonthlyPeriod::from_monthly_period(run_id, "POL-X", "BLK-B", &mp);

        assert_eq!(row.run_id, run_id);
        assert_eq!(row.policy_id, "POL-X");
        assert_eq!(row.block_id, "BLK-B");
        assert_eq!(row.month, mp.month);
        assert_eq!(row.bom_account_value, mp.bom_account_value);
        assert_eq!(row.bom_inforce, mp.bom_inforce);
        assert_eq!(row.premium, mp.premium);
        assert_eq!(row.coi_charge, mp.coi_charge);
        assert_eq!(row.expense_charges, mp.expense_charges);
        assert_eq!(row.gmdb_fee, mp.gmdb_fee);
        assert_eq!(row.glwb_fee, mp.glwb_fee);
        assert_eq!(row.glwb_payment, mp.glwb_payment);
        assert_eq!(row.gmab_fee, mp.gmab_fee);
        assert_eq!(row.gmmb_fee, mp.gmmb_fee);
        assert_eq!(row.gmib_fee, mp.gmib_fee);
        assert_eq!(row.gmab_topup, mp.gmab_topup);
        assert_eq!(row.gmib_payment, mp.gmib_payment);
        assert_eq!(row.interest_credited, mp.interest_credited);
        assert_eq!(row.death_benefit, mp.death_benefit);
        assert_eq!(row.death_claims, mp.death_claims);
        assert_eq!(row.surrender_value, mp.surrender_value);
        assert_eq!(row.surrender_benefits, mp.surrender_benefits);
        assert_eq!(row.eom_account_value, mp.eom_account_value);
        assert_eq!(row.eom_inforce, mp.eom_inforce);
        assert_eq!(row.mortality_rate, mp.mortality_rate);
        assert_eq!(row.lapse_rate, mp.lapse_rate);
        assert_eq!(row.av_released_at_death, mp.av_released_at_death);
        assert_eq!(row.av_released_at_lapse, mp.av_released_at_lapse);
        assert_eq!(row.av_released_at_maturity, mp.av_released_at_maturity);
        assert_eq!(row.present_value, mp.present_value);
        assert_eq!(row.nlg_active, 1u8, "nlg_active=true should map to 1");
        assert_eq!(row.loan_balance, mp.loan_balance);
        assert_eq!(row.loan_interest, mp.loan_interest);
        assert_eq!(row.overloan, 0u8, "overloan=false should map to 0");
        assert_eq!(row.maturity_benefit, mp.maturity_benefit);
        assert_eq!(row.withdrawal_amount, mp.withdrawal_amount);
        assert_eq!(
            row.withdrawal_surrender_charge,
            mp.withdrawal_surrender_charge
        );
        assert_eq!(row.withdrawal_fee, mp.withdrawal_fee);
        assert_eq!(
            row.tax_7702_qualifies, 1u8,
            "tax_7702_qualifies=true should map to 1"
        );
        assert_eq!(row.tax_7702_limit, mp.tax_7702_limit);
        assert_eq!(row.tax_7702_actual, mp.tax_7702_actual);
        assert_eq!(row.tax_7702_excess, mp.tax_7702_excess);
        assert_eq!(row.premium_refund, mp.premium_refund);
        assert_eq!(row.cvat_db_increase, mp.cvat_db_increase);
        assert_eq!(row.lapse_prevention_top_up, mp.lapse_prevention_top_up);
    }

    // ── T-1.5: build_policy_to_block_map ─────────────────────────────────
    #[test]
    fn build_policy_to_block_map_covers_all_policies() {
        use crate::alm::{BlockState, PolicyStateEntry};
        use chrono::NaiveDate;
        use flexible_engine::{PolicyOverrides, PolicyState};

        fn entry(pid: &str) -> PolicyStateEntry {
            PolicyStateEntry {
                policy_id: pid.to_string(),
                state: PolicyState::with_details(100.0, 100_000.0, 35),
                product_key: "test".to_string(),
                product_id: "test".to_string(),
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 1_200.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                vul_returns: None,
                contract: crate::alm::ContractState::None,
            }
        }

        let block_states = vec![
            BlockState {
                block_id: "A".to_string(),
                asset_portfolio: crate::alm::AssetPortfolio::new(0.0),
                policies: vec![entry("p1"), entry("p2")],
                credited_rates: std::collections::BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: std::collections::BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            },
            BlockState {
                block_id: "B".to_string(),
                asset_portfolio: crate::alm::AssetPortfolio::new(0.0),
                policies: vec![entry("p3")],
                credited_rates: std::collections::BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: std::collections::BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            },
        ];

        let m = build_policy_to_block_map(&block_states);
        assert_eq!(m.get("p1").map(|s| s.as_str()), Some("A"));
        assert_eq!(m.get("p2").map(|s| s.as_str()), Some("A"));
        assert_eq!(m.get("p3").map(|s| s.as_str()), Some("B"));
        assert_eq!(m.len(), 3);
    }

    // ── T-1.5: build_monthly_period_rows ─────────────────────────────────
    #[test]
    fn build_monthly_period_rows_tags_correct_block_id() {
        let run_id = Uuid::new_v4();
        let mut audit_periods: HashMap<String, Vec<MonthlyPeriod>> = HashMap::new();
        audit_periods.insert(
            "pol-1".to_string(),
            vec![MonthlyPeriod::new(1, 10_000.0, 1.0)],
        );

        let mut p2b: HashMap<String, String> = HashMap::new();
        p2b.insert("pol-1".to_string(), "BLK-Z".to_string());

        let rows = build_monthly_period_rows(run_id, &audit_periods, &p2b);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].block_id, "BLK-Z");
        assert_eq!(rows[0].policy_id, "pol-1");
    }

    #[test]
    fn build_monthly_period_rows_uses_empty_block_id_for_unknown_policy() {
        let run_id = Uuid::new_v4();
        let mut audit_periods: HashMap<String, Vec<MonthlyPeriod>> = HashMap::new();
        audit_periods.insert(
            "pol-unknown".to_string(),
            vec![MonthlyPeriod::new(1, 5_000.0, 1.0)],
        );

        let p2b: HashMap<String, String> = HashMap::new(); // empty map

        let rows = build_monthly_period_rows(run_id, &audit_periods, &p2b);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].block_id, ""); // defensive fallback
    }

    // ════════════════════════════════════════════════════════════════
    // Slice 2: policy_reserve_breakdown (T-2.1 through T-2.4)
    // ════════════════════════════════════════════════════════════════

    // ── T-2.2: ClickhouseReserveComponent serde round-trip ───────────
    #[test]
    fn clickhouse_reserve_component_serde_round_trip() {
        let run_id = Uuid::new_v4();
        let row = ClickhouseReserveComponent {
            run_id,
            policy_id: "POL-SERDE-1".to_string(),
            month: 12,
            basis_name: "statutory".to_string(),
            component: "total".to_string(),
            value: 98_765.43,
        };
        let json = serde_json::to_string(&row).unwrap();
        let back: ClickhouseReserveComponent = serde_json::from_str(&json).unwrap();
        assert_eq!(row, back);
    }

    // ── reserve-carry-path FR-4 per policy: provenance component rows ──
    #[test]
    fn provenance_rows_carry_the_reserve_legs_and_one_source_flag() {
        use crate::alm::{PolicyReserveProvenance, ReserveSource};
        let run_id = Uuid::new_v4();
        let p = PolicyReserveProvenance {
            reserve: 1_234.5,
            source: ReserveSource::CarriedFlat,
            release: -1.0,
            accrual: 2.5,
            true_up: 0.0,
        };
        let rows = provenance_to_components(run_id, "P7", 14, "statutory", &p);
        assert_eq!(rows.len(), 8);
        let get = |c: &str| {
            rows.iter()
                .find(|r| r.component == c)
                .unwrap_or_else(|| panic!("component {c}"))
                .value
        };
        assert_eq!(get("reserve"), 1_234.5);
        assert_eq!(
            (get("release"), get("accrual"), get("true_up")),
            (-1.0, 2.5, 0.0)
        );
        assert_eq!(
            (
                get("source_fired"),
                get("source_carried"),
                get("source_carried_flat"),
                get("source_released")
            ),
            (0.0, 0.0, 1.0, 0.0)
        );
        assert!(rows.iter().all(|r| r.policy_id == "P7"
            && r.month == 14
            && r.basis_name == "statutory"
            && r.run_id == run_id));

        // Through the builder, keyed like the breakdowns.
        let mut prov = HashMap::new();
        prov.insert(("P7".to_string(), 14, "statutory".to_string()), p);
        let built = build_reserve_component_rows(run_id, &HashMap::new(), &HashMap::new(), &prov);
        assert_eq!(built.len(), 8);
    }

    // ── T-2.3: build_reserve_component_rows — per-basis totals ────────
    #[test]
    fn build_reserve_component_rows_emits_one_row_per_basis_total() {
        let run_id = Uuid::new_v4();
        let mut periods = HashMap::new();
        let mut mp = MonthlyPeriod::new(1, 0.0, 1.0);
        mp.reserves.insert("statutory".into(), 12_345.67);
        mp.reserves.insert("tax".into(), 9_876.54);
        periods.insert("policy-1".into(), vec![mp]);

        let rows = build_reserve_component_rows(run_id, &periods, &HashMap::new(), &HashMap::new());

        // Exactly 2 rows (one per basis)
        assert_eq!(rows.len(), 2, "should emit one row per basis name");

        // All rows have component = "total"
        assert!(rows.iter().all(|r| r.component == "total"));

        // Correct values preserved
        let stat_row = rows.iter().find(|r| r.basis_name == "statutory").unwrap();
        assert_eq!(stat_row.value, 12_345.67);
        let tax_row = rows.iter().find(|r| r.basis_name == "tax").unwrap();
        assert_eq!(tax_row.value, 9_876.54);

        // Context fields set correctly
        assert_eq!(stat_row.run_id, run_id);
        assert_eq!(stat_row.policy_id, "policy-1");
        assert_eq!(stat_row.month, 1);
    }

    // ── T-2.3: build_reserve_component_rows — CG waterfall components ─
    #[test]
    fn build_reserve_component_rows_emits_cg_detail_components_per_field() {
        use flexible_engine::nlg::CgBucketPeriodDetail;

        let run_id = Uuid::new_v4();
        let mut periods = HashMap::new();

        // Build a CgBucketPeriodDetail with premium_routed_to = "CG2" and
        // coi_table_used = "B" so we can spot-check the indicator rows.
        let cg = CgBucketPeriodDetail {
            bom_cg1: 1_000.0,
            bom_cg2: 2_000.0,
            bom_cg3: 3_000.0,
            bom_cg_total: 6_000.0,
            gross_premium: 500.0,
            net_premium: 450.0,
            premium_routed_to: "CG2".to_string(), // indicator: cg2 = 1.0, cg1/cg3 = 0.0
            admin_fee: 10.0,
            expense_charge: 20.0,
            coi_table_used: "B".to_string(), // indicator: b_used = 1.0, a_used = 0.0
            cg_coi_rate: 0.0005,
            cg_naar: 50_000.0,
            cg_coi_charge: 25.0,
            total_charges: 55.0,
            charges_from_cg3: 30.0,
            charges_from_cg2: 15.0,
            charges_from_cg1: 10.0,
            cg1_interest: 3.0,
            cg2_interest: 6.0,
            cg3_interest: 9.0,
            annual_charge: 5.0,
            eom_cg1: 993.0,
            eom_cg2: 1_991.0,
            eom_cg3: 2_979.0,
            eom_cg_total: 5_963.0,
            nlg_test_performed: true,
            nlg_test_passed: false,
        };
        let mut mp = MonthlyPeriod::new(1, 0.0, 1.0);
        mp.cg_detail = Some(Box::new(cg));
        periods.insert("policy-1".into(), vec![mp]);

        let rows = build_reserve_component_rows(run_id, &periods, &HashMap::new(), &HashMap::new());

        // All rows should be cg_detail rows (no reserves HashMap entries)
        let cg_rows: Vec<_> = rows
            .iter()
            .filter(|r| r.basis_name == "cg_detail")
            .collect();

        // Design §8: 26 numeric/bool + 3 premium_routed_to + 2 coi_table = 31 rows
        assert_eq!(
            cg_rows.len(),
            31,
            "expected 31 cg_detail rows (26 numeric + 3 premium_routed_to + 2 coi_table)"
        );

        // Total rows == cg_rows (no per-basis rows when reserves is empty)
        assert_eq!(rows.len(), 31);

        // Spot-check numeric fields
        let bom_cg1 = cg_rows.iter().find(|r| r.component == "bom_cg1").unwrap();
        assert_eq!(bom_cg1.value, 1_000.0);

        // premium_routed_to indicators: CG2 active → cg2 = 1.0, cg1/cg3 = 0.0
        let rtd_cg1 = cg_rows
            .iter()
            .find(|r| r.component == "premium_routed_to_cg1")
            .unwrap();
        let rtd_cg2 = cg_rows
            .iter()
            .find(|r| r.component == "premium_routed_to_cg2")
            .unwrap();
        let rtd_cg3 = cg_rows
            .iter()
            .find(|r| r.component == "premium_routed_to_cg3")
            .unwrap();
        assert_eq!(
            rtd_cg1.value, 0.0,
            "cg1 indicator should be 0.0 when CG2 is active"
        );
        assert_eq!(
            rtd_cg2.value, 1.0,
            "cg2 indicator should be 1.0 when CG2 is active"
        );
        assert_eq!(
            rtd_cg3.value, 0.0,
            "cg3 indicator should be 0.0 when CG2 is active"
        );

        // coi_table indicators: B active → b_used = 1.0, a_used = 0.0
        let coi_a = cg_rows
            .iter()
            .find(|r| r.component == "coi_table_a_used")
            .unwrap();
        let coi_b = cg_rows
            .iter()
            .find(|r| r.component == "coi_table_b_used")
            .unwrap();
        assert_eq!(
            coi_a.value, 0.0,
            "a_used should be 0.0 when Table B is active"
        );
        assert_eq!(
            coi_b.value, 1.0,
            "b_used should be 1.0 when Table B is active"
        );

        // nlg_test_performed = true → 1.0; nlg_test_passed = false → 0.0
        let nlg_perf = cg_rows
            .iter()
            .find(|r| r.component == "nlg_test_performed")
            .unwrap();
        let nlg_pass = cg_rows
            .iter()
            .find(|r| r.component == "nlg_test_passed")
            .unwrap();
        assert_eq!(nlg_perf.value, 1.0);
        assert_eq!(nlg_pass.value, 0.0);
    }

    // ── T-2.3: empty reserves produces no rows ────────────────────────
    #[test]
    fn build_reserve_component_rows_empty_when_no_reserves_or_cg_detail() {
        let run_id = Uuid::new_v4();
        let mut periods = HashMap::new();
        // MonthlyPeriod::new produces empty reserves and no cg_detail
        periods.insert("pol-empty".into(), vec![MonthlyPeriod::new(1, 0.0, 1.0)]);

        let rows = build_reserve_component_rows(run_id, &periods, &HashMap::new(), &HashMap::new());
        assert_eq!(
            rows.len(),
            0,
            "no rows when reserves is empty and cg_detail is None"
        );
    }

    /// workbook-reserve-validation (REQ-240): the solve intermediates emit
    /// when present and are omitted when the recipe has no such stage; the
    /// unconditional prospective/adequacy pair always lands.
    /// workbook-reserve-validation PR-4 (T-233): stochastic breakdowns emit
    /// per-scenario NSL rows + CTE audit metadata; non-fan-out breakdowns
    /// omit them.
    /// The firing's expense-inflation factors reach the audit rows, one per
    /// calendar month, so the workbook can transcribe the DR's expense.
    #[test]
    fn breakdown_to_components_emits_expense_inflation_factors() {
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();
        let mut bd = ReserveBreakdown::identity(1_000.0, 1_000.0);
        let none = breakdown_to_components(run_id, "POL-1", 24, "vm20_dr", &bd);
        assert!(
            !none
                .iter()
                .any(|r| r.component.starts_with("expense_inflation_"))
        );

        bd.expense_inflation = Some(vec![1.0, 1.0, 1.001]);
        let rows = breakdown_to_components(run_id, "POL-1", 24, "vm20_dr", &bd);
        let got: Vec<(&str, f64)> = rows
            .iter()
            .filter(|r| r.component.starts_with("expense_inflation_"))
            .map(|r| (r.component.as_str(), r.value))
            .collect();
        assert_eq!(
            got,
            vec![
                ("expense_inflation_0", 1.0),
                ("expense_inflation_1", 1.0),
                ("expense_inflation_2", 1.001)
            ]
        );
    }

    #[test]
    fn breakdown_to_components_emits_scenario_nsls_and_cte_metadata() {
        use flexible_engine::aggregation::{AggregationKind, AggregationMetadata};
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();

        // Non-fan-out: no scenario rows, no CTE rows.
        let bd = ReserveBreakdown::identity(1_000.0, 1_000.0);
        let rows = breakdown_to_components(run_id, "POL-1", 24, "vm20_dr", &bd);
        assert!(
            !rows
                .iter()
                .any(|r| r.component.starts_with("scenario_") || r.component.starts_with("cte_")),
            "non-fan-out breakdowns must omit scenario/CTE rows"
        );

        // Fan-out: 4 scenario NSLs + CTE level/worst-n.
        let mut bd = ReserveBreakdown::identity(1_000.0, 1_000.0);
        let mut inner = Vec::new();
        for nsl in [900.0, 1_100.0, 950.0, 1_050.0] {
            let mut b = ReserveBreakdown::identity(nsl, nsl);
            b.nsl = nsl;
            inner.push(b);
        }
        bd.scenario_breakdowns = Some(inner);
        bd.aggregation_metadata = Some(AggregationMetadata {
            kind: AggregationKind::Cte,
            cte_level: Some(0.7),
            cte_worst_n_count: Some(2),
            cte_sorted_descending_indices: Some(vec![1, 3, 2, 0]),
            weights: None,
            scenario_count: 4,
        });
        let rows = breakdown_to_components(run_id, "POL-1", 24, "vm20_sr", &bd);
        let value = |name: &str| {
            rows.iter()
                .find(|r| r.component == name)
                .unwrap_or_else(|| panic!("missing component {name}"))
                .value
        };
        assert_eq!(value("scenario_0_nsl"), 900.0);
        assert_eq!(value("scenario_1_nsl"), 1_100.0);
        assert_eq!(value("scenario_3_nsl"), 1_050.0);
        assert_eq!(value("cte_level"), 0.7);
        assert_eq!(value("cte_worst_n_count"), 2.0);
        assert!(!rows.iter().any(|r| r.component.starts_with("block_")));
        assert_eq!(value("selected"), bd.nsl);

        // recipe-path-gpvad PR-3: the block statistic rides along and is
        // what posts.
        let mut audited = bd.clone();
        audited.block_gpvad = Some(flexible_engine::breakdown::BlockGpvadAudit {
            scenario_reserves: vec![10.0, 40.0, 20.0, 30.0],
            starting_assets: 5.0,
            stochastic_reserve: 35.0,
            cte_level: 0.7,
            allocated: 12.5,
            components: [
                ("dr".to_string(), 8.0),
                ("sr".to_string(), 35.0),
                ("reported".to_string(), 35.0),
            ]
            .into_iter()
            .collect(),
        });
        let rows = breakdown_to_components(run_id, "POL-1", 24, "vm20_sr", &audited);
        let value = |name: &str| {
            rows.iter()
                .find(|r| r.component == name)
                .unwrap_or_else(|| panic!("missing component {name}"))
                .value
        };
        assert_eq!(value("scenario_1_reserve"), 40.0);
        assert_eq!(value("block_starting_assets"), 5.0);
        assert_eq!(value("block_sr"), 35.0);
        assert_eq!(value("block_reported"), 35.0);
        assert_eq!(value("block_dr"), 8.0);
        assert_eq!(value("block_allocated"), 12.5);
        assert_eq!(value("selected"), 12.5, "the block allocation posts");
        assert_eq!(value("selected_reason_block_gpvad"), 1.0);
        assert!(
            !rows
                .iter()
                .any(|r| r.component == "selected_reason_reported_reserve")
        );
    }

    #[test]
    fn breakdown_to_components_emits_solve_intermediates_when_present() {
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();

        // Identity breakdown: no Alpha/Beta stage, no r-ratio denominator.
        let bd = ReserveBreakdown::identity(12_000.0, 12_000.0);
        let rows = breakdown_to_components(run_id, "POL-1", 6, "statutory", &bd);
        let comps: Vec<&str> = rows.iter().map(|r| r.component.as_str()).collect();
        assert!(comps.contains(&"prospective_reserve"));
        assert!(comps.contains(&"adequacy_ratio"));
        for absent in [
            "alpha",
            "beta",
            "expense_allowance",
            "pv_maturity_benefit",
            "guaranteed_maturity_fund",
            "guaranteed_maturity_premium_modal",
            "guaranteed_maturity_premium_annualized",
        ] {
            assert!(
                !comps.contains(&absent),
                "{absent} must be omitted when the recipe has no such stage"
            );
        }

        // CRVM-shaped breakdown: all intermediates present.
        let mut bd = ReserveBreakdown::identity(3_850.0, 3_850.0);
        bd.alpha = Some(1_070.36);
        bd.beta = Some(292.63);
        bd.expense_allowance = Some(1_863.62);
        // The commutation's pure-endowment PV travels with the solve
        // intermediates (0 when the guaranteed track does not endow).
        bd.pv_maturity_benefit = Some(4_019.75);
        bd.guaranteed_maturity_fund = Some(50_169.10);
        bd.adequacy_ratio = 0.0924;
        // ul-model-reg-gmf (REQ-351): full-f64 GMP values survive the mapper
        // untouched — modal and annualized travel together.
        bd.guaranteed_maturity_premium_modal = Some(287.123_456_789_012_3);
        bd.guaranteed_maturity_premium_annualized = Some(287.123_456_789_012_3 * 12.0);
        let rows = breakdown_to_components(run_id, "POL-1", 24, "statutory", &bd);
        let value = |name: &str| {
            rows.iter()
                .find(|r| r.component == name)
                .unwrap_or_else(|| panic!("missing component {name}"))
                .value
        };
        assert_eq!(value("alpha"), 1_070.36);
        assert_eq!(value("beta"), 292.63);
        assert_eq!(value("expense_allowance"), 1_863.62);
        assert_eq!(value("pv_maturity_benefit"), 4_019.75);
        assert_eq!(value("guaranteed_maturity_fund"), 50_169.10);
        assert_eq!(value("adequacy_ratio"), 0.0924);
        assert_eq!(value("prospective_reserve"), 3_850.0);
        assert_eq!(
            value("guaranteed_maturity_premium_modal").to_bits(),
            287.123_456_789_012_3_f64.to_bits(),
            "GMP must survive at full f64 precision"
        );
        assert_eq!(
            value("guaranteed_maturity_premium_annualized").to_bits(),
            (287.123_456_789_012_3_f64 * 12.0).to_bits()
        );
    }

    // ── T-5b.2a: breakdown_to_components basic reserve path ──────────────
    #[test]
    fn breakdown_to_components_basic_reserve_no_deficiency_no_floors() {
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();
        let bd = ReserveBreakdown::identity(12_000.0, 12_000.0);

        let rows = breakdown_to_components(run_id, "POL-1", 6, "statutory", &bd);

        // Expected: crvm_reserve, nsl, selected, selected_reason_nsl (no deficiency, no floors)
        let comps: Vec<&str> = rows.iter().map(|r| r.component.as_str()).collect();
        assert!(comps.contains(&"crvm_reserve"), "missing crvm_reserve");
        assert!(comps.contains(&"nsl"), "missing nsl");
        assert!(comps.contains(&"selected"), "missing selected");
        assert!(
            comps.contains(&"selected_reason_nsl"),
            "missing selected_reason_nsl"
        );

        // deficiency_addition omitted when zero
        assert!(
            !comps.contains(&"deficiency_addition"),
            "deficiency_addition should be omitted when 0"
        );

        // No floor or offset rows expected
        assert!(
            !comps.iter().any(|c| c.starts_with("floor_")),
            "no floor rows expected"
        );
        assert!(
            !comps.iter().any(|c| c.starts_with("offset_")),
            "no offset rows expected"
        );

        let crvm_row = rows.iter().find(|r| r.component == "crvm_reserve").unwrap();
        assert_eq!(crvm_row.value, 12_000.0);
        assert_eq!(crvm_row.run_id, run_id);
        assert_eq!(crvm_row.policy_id, "POL-1");
        assert_eq!(crvm_row.month, 6);
        assert_eq!(crvm_row.basis_name, "statutory");

        let selected_row = rows.iter().find(|r| r.component == "selected").unwrap();
        assert_eq!(selected_row.value, 12_000.0, "selected falls back to nsl");
    }

    // ── T-5b.2b: breakdown_to_components with deficiency and floor binding ─
    #[test]
    fn breakdown_to_components_deficiency_and_binding_floor() {
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();
        let bd = ReserveBreakdown {
            carry_path: None,
            carry_crvm: None,
            expense_inflation: None,
            prospective_reserve: 100.0,
            pv_benefits: None,
            adequacy_ratio: 0.8,
            crvm_reserve: 80.0,
            alpha: None,
            beta: None,
            expense_allowance: None,
            pv_maturity_benefit: None,
            guaranteed_maturity_fund: None,
            guaranteed_maturity_premium_modal: None,
            guaranteed_maturity_premium_annualized: None,
            alt_min_gmp_modal: None,
            alt_min_gmp_annualized: None,
            alt_min_guaranteed_maturity_fund: None,
            alt_min_adequacy_ratio: None,
            alt_min_prospective_reserve: None,
            alt_min_crvm_reserve: None,
            deficiency_addition: 20.0,
            subtotal: 100.0,
            floored_reserve: 105.0,
            binding_floor_index: Some(0),
            binding_floor_name: Some("cash_surrender_value".to_string()),
            floor_values: vec![105.0, 50.0],
            offset_values: vec![-25.0],
            offset_total: -25.0,
            nsl: 80.0,
            segments: None,
            selector_choice: None,
            segment_deficiency: None,
            scenario_breakdowns: None,
            aggregation_metadata: None,
            sr_status: None,
            sert_metadata: None,
            reported_reserve_components: None,
            reported_reserve: None,
            liability_duration: None,
            pv_expenses_by_name: Default::default(),
            net_cash_flows: None,
            scenario_name: None,
            block_gpvad: None,
        };

        let rows = breakdown_to_components(run_id, "POL-2", 12, "vm20_dr", &bd);
        let comps: Vec<&str> = rows.iter().map(|r| r.component.as_str()).collect();

        // Deficiency present → row emitted
        assert!(
            comps.contains(&"deficiency_addition"),
            "deficiency_addition should appear when non-zero"
        );
        let def_row = rows
            .iter()
            .find(|r| r.component == "deficiency_addition")
            .unwrap();
        assert_eq!(def_row.value, 20.0);

        // Two floors
        assert!(comps.contains(&"floor_0"), "floor_0 missing");
        assert!(comps.contains(&"floor_1"), "floor_1 missing");
        let fl0 = rows.iter().find(|r| r.component == "floor_0").unwrap();
        let fl1 = rows.iter().find(|r| r.component == "floor_1").unwrap();
        assert_eq!(fl0.value, 105.0);
        assert_eq!(fl1.value, 50.0);

        // One offset
        assert!(comps.contains(&"offset_0"), "offset_0 missing");
        let off0 = rows.iter().find(|r| r.component == "offset_0").unwrap();
        assert_eq!(off0.value, -25.0);

        // NSL
        let nsl_row = rows.iter().find(|r| r.component == "nsl").unwrap();
        assert_eq!(nsl_row.value, 80.0);

        // Selected = nsl (no reported_reserve)
        let sel_row = rows.iter().find(|r| r.component == "selected").unwrap();
        assert_eq!(sel_row.value, 80.0);

        // Binding floor index = 0 → selected_reason_floor_0
        assert!(
            comps.contains(&"selected_reason_floor_0"),
            "should emit selected_reason_floor_0"
        );
        assert!(
            !comps.contains(&"selected_reason_nsl"),
            "selected_reason_nsl should not appear"
        );
        assert!(
            !comps.contains(&"selected_reason_reported_reserve"),
            "reported_reserve reason absent"
        );

        // xxx-axxx (REQ-420): ActualGross-gate breakdowns carry no alt-min
        // fields, so no alt_min_* rows appear — the pre-feature deficient
        // golden's row set is unchanged.
        assert!(
            !comps.iter().any(|c| c.starts_with("alt_min_")),
            "no alt_min_* rows without the Gmp-gate audit fields"
        );
    }

    // ── xxx-axxx T-412: alt-min chain rows under the Gmp gate (REQ-420/421) ─
    #[test]
    fn breakdown_to_components_alt_min_chain_under_gmp_gate() {
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();
        let mut bd = ReserveBreakdown::identity(100.0, 130.0);
        bd.crvm_reserve = 100.0;
        bd.deficiency_addition = 30.0;
        bd.subtotal = 130.0;
        bd.nsl = 130.0;
        bd.alt_min_gmp_modal = Some(21.406_789_12);
        bd.alt_min_gmp_annualized = Some(256.881_469_44);
        bd.alt_min_guaranteed_maturity_fund = Some(512.25);
        bd.alt_min_adequacy_ratio = Some(0.97);
        bd.alt_min_prospective_reserve = Some(134.02);
        bd.alt_min_crvm_reserve = Some(130.0);

        let rows = breakdown_to_components(run_id, "POL-3", 24, "statutory_model_reg", &bd);
        let get = |name: &str| {
            rows.iter()
                .find(|r| r.component == name)
                .unwrap_or_else(|| panic!("row `{name}` missing"))
                .value
        };

        // All six alt-min rows present, full f64 (no rounding).
        assert_eq!(get("alt_min_gmp_modal"), 21.406_789_12);
        assert_eq!(get("alt_min_gmp_annualized"), 256.881_469_44);
        assert_eq!(get("alt_min_guaranteed_maturity_fund"), 512.25);
        assert_eq!(get("alt_min_adequacy_ratio"), 0.97);
        assert_eq!(get("alt_min_prospective_reserve"), 134.02);
        assert_eq!(get("alt_min_crvm_reserve"), 130.0);

        // REQ-421: the addition is re-derivable from the emitted fields.
        assert_eq!(
            get("deficiency_addition"),
            (get("alt_min_crvm_reserve") - get("crvm_reserve")).max(0.0)
        );
    }

    // ── xxx-axxx T-461: per-segment deficiency rows (REQ-443) ─
    #[test]
    fn breakdown_to_components_segment_deficiency_rows() {
        use flexible_engine::breakdown::{ReserveBreakdown, SegmentDeficiencyBreakdown};

        let run_id = Uuid::new_v4();
        let mut bd = ReserveBreakdown::identity(100.0, 130.0);
        bd.deficiency_addition = 30.0;
        bd.subtotal = 130.0;
        bd.nsl = 130.0;
        bd.segment_deficiency = Some(vec![
            SegmentDeficiencyBreakdown {
                start_policy_month: 1,
                end_policy_month: 13,
                deficiency_beta: 0.0,
                gate_premium_monthly: 16.0,
                deficient: false,
                pv_shortfall: 0.0,
            },
            SegmentDeficiencyBreakdown {
                start_policy_month: 13,
                end_policy_month: 121,
                deficiency_beta: 19.25,
                gate_premium_monthly: 16.0,
                deficient: true,
                pv_shortfall: 30.0,
            },
        ]);
        let rows = breakdown_to_components(run_id, "POL-4", 24, "xxx_stat", &bd);
        let get = |name: &str| {
            rows.iter()
                .find(|r| r.component == name)
                .unwrap_or_else(|| panic!("row `{name}` missing"))
                .value
        };
        assert_eq!(get("seg_def_0_beta"), 0.0);
        assert_eq!(get("seg_def_0_deficient"), 0.0);
        assert_eq!(get("seg_def_1_beta"), 19.25);
        assert_eq!(get("seg_def_1_deficient"), 1.0);
        assert_eq!(get("seg_def_1_pv_shortfall"), 30.0);
        // No rows for other-variant breakdowns.
        let plain = ReserveBreakdown::identity(1.0, 1.0);
        let rows2 = breakdown_to_components(run_id, "POL-4", 24, "stat", &plain);
        assert!(!rows2.iter().any(|r| r.component.starts_with("seg_def_")));
    }

    // ── T-5b.2c: breakdown_to_components with reported_reserve (Phase 14) ─
    #[test]
    fn breakdown_to_components_reported_reserve_wins() {
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();
        let mut bd = ReserveBreakdown::identity(100.0, 100.0);
        bd.reported_reserve = Some(250.0); // Phase 14 MaxOf result

        let rows = breakdown_to_components(run_id, "POL-3", 1, "vm20_dr", &bd);
        let comps: Vec<&str> = rows.iter().map(|r| r.component.as_str()).collect();

        let sel = rows.iter().find(|r| r.component == "selected").unwrap();
        assert_eq!(
            sel.value, 250.0,
            "selected should be reported_reserve when Phase 14 populated it"
        );
        assert!(comps.contains(&"selected_reason_reported_reserve"));
        assert!(!comps.contains(&"selected_reason_nsl"));
        assert!(
            !comps
                .iter()
                .any(|c| c.starts_with("selected_reason_floor_"))
        );
    }

    // ── T-5b.2d: build_reserve_component_rows with non-empty breakdowns ───
    #[test]
    fn build_reserve_component_rows_emits_breakdown_components() {
        use flexible_engine::breakdown::ReserveBreakdown;

        let run_id = Uuid::new_v4();
        let bd = ReserveBreakdown::identity(15_000.0, 15_000.0);
        let mut breakdowns = HashMap::new();
        breakdowns.insert(("POL-BD".to_string(), 3u32, "statutory".to_string()), bd);

        // empty audit_periods — only breakdown path fires
        let rows =
            build_reserve_component_rows(run_id, &HashMap::new(), &breakdowns, &HashMap::new());

        assert!(
            !rows.is_empty(),
            "should produce rows from the breakdown map"
        );
        assert!(rows.iter().all(|r| r.policy_id == "POL-BD"));
        assert!(rows.iter().all(|r| r.month == 3));
        assert!(rows.iter().all(|r| r.basis_name == "statutory"));
        assert!(rows.iter().any(|r| r.component == "crvm_reserve"));
        assert!(rows.iter().any(|r| r.component == "selected"));
    }

    // ── T-3.2: ClickhouseBlockAsset serde round-trip ─────────────────────
    #[test]
    fn clickhouse_block_asset_serde_round_trip() {
        let run_id = Uuid::new_v4();
        let row = ClickhouseBlockAsset {
            run_id,
            block_id: "BLK-01".to_string(),
            month: 6,
            coupon_income_bonds_monthly: 1_250.0,
            coupon_income_mbs_monthly: 400.0,
            swap_net_income_monthly: -50.0,
            earning_base: 500_000.0,
            earned_rate_monthly: 0.003200,
            portfolio_cash: 15_000.0,
            portfolio_book_value: 515_000.0,
            portfolio_market_value: 517_500.0,
            mtm_delta: 2_500.0,
        };
        let json = serde_json::to_string(&row).unwrap();
        let back: ClickhouseBlockAsset = serde_json::from_str(&json).unwrap();
        assert_eq!(row, back);
    }

    // ── T-3.3: build_block_asset_rows derives all 9 fields correctly ──────
    #[test]
    fn build_block_asset_rows_two_months_computes_mtm_delta() {
        use crate::alm::bond_portfolio::BondHolding;
        use crate::alm::{AssetPortfolio, BlockState, MonthlyBlockResult};
        use std::collections::HashMap;

        // Build a minimal BondHolding: $500K par, 6% coupon
        // Monthly bond income = 500_000 × 0.06 / 12 = 2_500
        let bond = BondHolding {
            holding_id: "T001".to_string(),
            par_value: 500_000.0,
            coupon_rate: 0.06,
            remaining_months: 120,
            purchase_yield: 0.06,
            rating: "1".to_string(),
            asset_class: "Corporate".to_string(),
            purchase_spread: 0.0,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: 0.0,
            pik_rate_trigger: None,
        };

        // Month 0 portfolio: cash=$15K, book=$515K, market=$520K
        let mut p0 = AssetPortfolio::with_bonds(15_000.0, vec![bond.clone()]);
        p0.market_value = 520_000.0;

        // Month 1 portfolio: same bonds, market MV grew to $522.5K
        let mut p1 = AssetPortfolio::with_bonds(15_000.0, vec![bond.clone()]);
        p1.market_value = 522_500.0;

        let run_id = Uuid::new_v4();
        let block = BlockState {
            block_id: "BLK-TEST".to_string(),
            asset_portfolio: p0.clone(),
            policies: vec![],
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: vec![],
            credited_rate_history: vec![],
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: vec![
                MonthlyBlockResult {
                    reserve_movements: Default::default(),
                    month: 0,
                    credited_rate: 0.04,
                    earned_rate: 0.06,
                    cash_flows: crate::alm::BlockCashFlows::default(),
                    by_product: Default::default(),
                    ending_asset_portfolio: p0,
                    total_account_value: 490_000.0,
                    total_reserves: HashMap::new(),
                    total_policy_loans: 0.0,
                    policy_count: 10,
                    total_eom_inforce: 10.0,
                    total_face_amount: 0.0,
                    total_surrender_value: 0.0,
                    total_guaranteed_cash_value: 0.0,
                    total_side_fund: 0.0,
                    total_side_fund_owed: 0.0,
                    par_wl: Default::default(),
                    realized_gains: 0.0,
                    va_greeks: None,
                    ul_greeks: None,
                    hedge_attribution: None,
                    reinsurance: None,
                },
                MonthlyBlockResult {
                    reserve_movements: Default::default(),
                    month: 1,
                    credited_rate: 0.04,
                    earned_rate: 0.06,
                    cash_flows: crate::alm::BlockCashFlows::default(),
                    by_product: Default::default(),
                    ending_asset_portfolio: p1,
                    total_account_value: 490_500.0,
                    total_reserves: HashMap::new(),
                    total_policy_loans: 0.0,
                    policy_count: 10,
                    total_eom_inforce: 10.0,
                    total_face_amount: 0.0,
                    total_surrender_value: 0.0,
                    total_guaranteed_cash_value: 0.0,
                    total_side_fund: 0.0,
                    total_side_fund_owed: 0.0,
                    par_wl: Default::default(),
                    realized_gains: 0.0,
                    va_greeks: None,
                    ul_greeks: None,
                    hedge_attribution: None,
                    reinsurance: None,
                },
            ],
        };

        let rows = build_block_asset_rows(run_id, &[block]);
        assert_eq!(rows.len(), 2, "one row per month");

        let r0 = &rows[0];
        assert_eq!(r0.block_id, "BLK-TEST");
        assert_eq!(r0.month, 0);
        // bond_par=500K, no MBS, no swaps
        assert_eq!(r0.earning_base, 500_000.0);
        assert!(
            (r0.coupon_income_bonds_monthly - 2_500.0).abs() < 1e-6,
            "expected 2500, got {}",
            r0.coupon_income_bonds_monthly
        );
        assert_eq!(r0.coupon_income_mbs_monthly, 0.0);
        assert_eq!(r0.swap_net_income_monthly, 0.0);
        // earned_rate_monthly = 2500 / 500_000 = 0.005
        assert!(
            (r0.earned_rate_monthly - 0.005).abs() < 1e-9,
            "expected 0.005, got {}",
            r0.earned_rate_monthly
        );
        assert_eq!(r0.portfolio_cash, 15_000.0);
        assert_eq!(r0.portfolio_market_value, 520_000.0);
        // Month 0: prior_market_value=0 → delta=520_000
        assert!(
            (r0.mtm_delta - 520_000.0).abs() < 1e-6,
            "month-0 delta should equal market_value, got {}",
            r0.mtm_delta
        );

        let r1 = &rows[1];
        assert_eq!(r1.month, 1);
        assert_eq!(r1.portfolio_market_value, 522_500.0);
        // Month 1: delta = 522_500 - 520_000 = 2_500
        assert!(
            (r1.mtm_delta - 2_500.0).abs() < 1e-6,
            "month-1 delta should be 2500, got {}",
            r1.mtm_delta
        );
    }

    // ── T-3.3b: build_block_asset_rows empty when no month results ────────
    #[test]
    fn build_block_asset_rows_empty_when_no_month_results() {
        use crate::alm::{AssetPortfolio, BlockState};
        let run_id = Uuid::new_v4();
        let block = BlockState {
            block_id: "EMPTY".to_string(),
            asset_portfolio: AssetPortfolio::new(0.0),
            policies: vec![],
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: vec![],
            credited_rate_history: vec![],
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: vec![],
        };
        let rows = build_block_asset_rows(run_id, &[block]);
        assert!(rows.is_empty(), "no rows when month_results is empty");
    }

    // ── scenario-based reserve: pure mapper (T-012 / T-015) ───────────────

    /// Build a `MonthlyBlockResult` carrying a chosen net cash flow (carrier-
    /// signed) and formula reserves. `net_cash_flow = −L_t`, so a negative value
    /// is a net liability *outflow* of `−net_cash_flow`.
    fn sr_month(
        month: u32,
        net_cash_flow: f64,
        reserves: &[(&str, f64)],
    ) -> crate::alm::MonthlyBlockResult {
        use crate::alm::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};
        let mut total_reserves = std::collections::HashMap::new();
        for (k, v) in reserves {
            total_reserves.insert((*k).to_string(), *v);
        }
        MonthlyBlockResult {
            reserve_movements: Default::default(),
            by_product: Default::default(),
            month,
            credited_rate: 0.0,
            earned_rate: 0.0,
            cash_flows: BlockCashFlows {
                net_cash_flow,
                ..Default::default()
            },
            ending_asset_portfolio: AssetPortfolio::new(0.0),
            total_account_value: 0.0,
            total_reserves,
            total_policy_loans: 0.0,
            policy_count: 1,
            total_eom_inforce: 1.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        }
    }

    fn zero_rate() -> crate::alm::ScenarioRate {
        use flexible_engine::assumption_bundle::Frequency;
        crate::alm::ScenarioRate {
            label: None,
            rates: vec![0.0],
            frequency: Frequency::Monthly,
        }
    }

    fn sr_results(
        block: &str,
        months: Vec<crate::alm::MonthlyBlockResult>,
    ) -> std::collections::HashMap<String, Vec<crate::alm::MonthlyBlockResult>> {
        let mut m = std::collections::HashMap::new();
        m.insert(block.to_string(), months);
        m
    }

    fn sr_config(
        block: &str,
        spec: crate::alm::ScenarioBasedReserve,
    ) -> std::collections::HashMap<String, Vec<crate::alm::ScenarioBasedReserve>> {
        let mut m = std::collections::HashMap::new();
        m.insert(block.to_string(), vec![spec]);
        m
    }

    #[test]
    fn scenario_reserve_report_only_level_and_unfolding() {
        use crate::alm::{ConsumptionMode, ScenarioBasedReserve};
        let run_id = Uuid::new_v4();
        // Outflows of 100, 100, then runoff (0) at month 2.
        let results = sr_results(
            "B",
            vec![
                sr_month(0, -100.0, &[]),
                sr_month(1, -100.0, &[]),
                sr_month(2, 0.0, &[]),
            ],
        );
        let spec = ScenarioBasedReserve {
            name: "sba".into(),
            prescribed_rates: vec![zero_rate()],
            valuation_months: vec![0, 1],
            consumption: ConsumptionMode::ReportOnly,
        };
        let rows = build_block_scenario_reserve_rows(run_id, &results, &sr_config("B", spec));

        assert_eq!(rows.len(), 2, "one row per valuation month");
        // Sorted by valuation_month. M=0 PVs [100,100,0]=200; M=1 PVs [100,0]=100.
        assert_eq!(rows[0].valuation_month, 0);
        assert!((rows[0].reserve_value - 200.0).abs() < 1e-9);
        assert_eq!(rows[0].consumption_mode, "report_only");
        assert_eq!(rows[0].r_base, 0.0);
        assert_eq!(rows[0].truncated, 0, "liability ran off → not truncated");
        assert_eq!(rows[1].valuation_month, 1);
        assert!((rows[1].reserve_value - 100.0).abs() < 1e-9);
    }

    #[test]
    fn scenario_reserve_binding_scenario_label_recorded() {
        use crate::alm::{ConsumptionMode, ScenarioBasedReserve, ScenarioRate};
        use flexible_engine::assumption_bundle::Frequency;
        let run_id = Uuid::new_v4();
        let results = sr_results("B", vec![sr_month(0, -100.0, &[]), sr_month(1, 0.0, &[])]);
        let low = ScenarioRate {
            label: Some("low".into()),
            rates: vec![0.001],
            frequency: Frequency::Monthly,
        };
        let high = ScenarioRate {
            label: Some("high".into()),
            rates: vec![0.02],
            frequency: Frequency::Monthly,
        };
        let spec = ScenarioBasedReserve {
            name: "sba".into(),
            prescribed_rates: vec![high, low],
            valuation_months: vec![0],
            consumption: ConsumptionMode::ReportOnly,
        };
        let rows = build_block_scenario_reserve_rows(run_id, &results, &sr_config("B", spec));
        // Lower rate ⇒ higher PV ⇒ binding.
        assert_eq!(rows[0].binding_scenario, "low");
    }

    #[test]
    fn scenario_reserve_adjustment_top_up_nets_and_floors() {
        use crate::alm::{ConsumptionMode, ScenarioBasedReserve};
        let run_id = Uuid::new_v4();
        // Level at M=0 (zero rate) = 100 + 100 = 200.
        let mk = |crvm: f64| {
            sr_results(
                "B",
                vec![
                    sr_month(0, -100.0, &[("crvm", crvm)]),
                    sr_month(1, -100.0, &[("crvm", crvm)]),
                    sr_month(2, 0.0, &[("crvm", crvm)]),
                ],
            )
        };
        let spec = |floor: bool| ScenarioBasedReserve {
            name: "calm".into(),
            prescribed_rates: vec![zero_rate()],
            valuation_months: vec![0],
            consumption: ConsumptionMode::AdjustmentTopUp {
                net_against: "crvm".into(),
                floor_at_zero: floor,
            },
        };

        // R_base below the level ⇒ positive top-up.
        let rows =
            build_block_scenario_reserve_rows(run_id, &mk(150.0), &sr_config("B", spec(true)));
        assert!((rows[0].reserve_value - 50.0).abs() < 1e-9);
        assert_eq!(rows[0].r_base, 150.0);
        assert_eq!(rows[0].consumption_mode, "adjustment_top_up");

        // R_base above the level ⇒ floored to 0 (floor on) / negative (floor off).
        let floored =
            build_block_scenario_reserve_rows(run_id, &mk(300.0), &sr_config("B", spec(true)));
        assert_eq!(floored[0].reserve_value, 0.0);
        let unfloored =
            build_block_scenario_reserve_rows(run_id, &mk(300.0), &sr_config("B", spec(false)));
        assert!((unfloored[0].reserve_value - (-100.0)).abs() < 1e-9);
    }

    #[test]
    fn scenario_reserve_skips_valuation_month_past_horizon() {
        use crate::alm::{ConsumptionMode, ScenarioBasedReserve};
        let run_id = Uuid::new_v4();
        let results = sr_results("B", vec![sr_month(0, -100.0, &[]), sr_month(1, 0.0, &[])]);
        let spec = ScenarioBasedReserve {
            name: "sba".into(),
            prescribed_rates: vec![zero_rate()],
            valuation_months: vec![0, 5], // 5 is past the 2-month horizon
            consumption: ConsumptionMode::ReportOnly,
        };
        let rows = build_block_scenario_reserve_rows(run_id, &results, &sr_config("B", spec));
        assert_eq!(rows.len(), 1, "month past horizon is skipped");
        assert_eq!(rows[0].valuation_month, 0);
    }

    #[test]
    fn scenario_reserve_flags_truncation_when_no_runoff() {
        use crate::alm::{ConsumptionMode, ScenarioBasedReserve};
        let run_id = Uuid::new_v4();
        // Outflow still 100 at the final projected month ⇒ no runoff ⇒ truncated.
        let results = sr_results(
            "B",
            vec![
                sr_month(0, -100.0, &[]),
                sr_month(1, -100.0, &[]),
                sr_month(2, -100.0, &[]),
            ],
        );
        let spec = ScenarioBasedReserve {
            name: "sba".into(),
            prescribed_rates: vec![zero_rate()],
            valuation_months: vec![0],
            consumption: ConsumptionMode::ReportOnly,
        };
        let rows = build_block_scenario_reserve_rows(run_id, &results, &sr_config("B", spec));
        assert_eq!(rows[0].truncated, 1);
    }

    #[test]
    fn scenario_reserve_empty_or_missing_config_yields_no_rows() {
        use crate::alm::{ConsumptionMode, ScenarioBasedReserve};
        let run_id = Uuid::new_v4();
        let results = sr_results("B", vec![sr_month(0, -100.0, &[])]);
        // Empty config ⇒ no rows (NFR-001 at the mapper level).
        let empty = std::collections::HashMap::new();
        assert!(build_block_scenario_reserve_rows(run_id, &results, &empty).is_empty());
        // Config for a block absent from results ⇒ no rows.
        let spec = ScenarioBasedReserve {
            name: "sba".into(),
            prescribed_rates: vec![zero_rate()],
            valuation_months: vec![0],
            consumption: ConsumptionMode::ReportOnly,
        };
        let other = build_block_scenario_reserve_rows(run_id, &results, &sr_config("OTHER", spec));
        assert!(other.is_empty());
    }

    // ── block-liability-detail: pure mapping (T-1.3) ─────────────────────

    fn sample_block_result() -> crate::alm::MonthlyBlockResult {
        use crate::alm::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};
        let mut reserves = std::collections::HashMap::new();
        reserves.insert("statutory".to_string(), 12_345.67);
        reserves.insert("gaap".to_string(), 9_876.54);
        MonthlyBlockResult {
            reserve_movements: Default::default(),
            by_product: Default::default(),
            month: 7,
            credited_rate: 0.04,
            earned_rate: 0.045,
            cash_flows: BlockCashFlows {
                premiums_received: 1000.0,
                death_claims_paid: 200.0,
                surrender_benefits_paid: 50.0,
                maturity_benefits_paid: 25.0,
                expenses_paid: 30.0,
                policy_charges_deducted: 42.0,
                acquisition_expense: 17.0,
                maintenance_expense: 8.0,
                net_cash_flow: 653.0,
                items: Default::default(),
            },
            ending_asset_portfolio: AssetPortfolio::new(1000.0),
            total_account_value: 500_000.0,
            total_reserves: reserves,
            total_policy_loans: 1234.0,
            policy_count: 6,
            total_eom_inforce: 5.5,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        }
    }

    #[test]
    fn block_liability_row_maps_all_fields() {
        let run_id = Uuid::new_v4();
        let r = sample_block_result();
        let row = build_block_liability_row(run_id, "BLK-1", &r);
        assert_eq!(row.run_id, run_id);
        assert_eq!(row.block_id, "BLK-1");
        assert_eq!(row.month, 7);
        assert_eq!(row.total_premium, 1000.0);
        assert_eq!(row.total_death_claims, 200.0);
        assert_eq!(row.total_surrender_benefits, 50.0);
        assert_eq!(row.total_maturity_benefits, 25.0);
        assert_eq!(row.total_expenses, 30.0);
        // Distinct from every other value in the fixture: a row builder that
        // mapped policy charges onto the wrong column, or dropped them, would
        // pass against a zero. 1000 − 200 − 50 − 25 − 30 − 42 = 653.
        assert_eq!(row.total_policy_charges, 42.0);
        // Distinct from each other and from every other value: a builder that
        // summed the two components, dropped one, or swapped them would pass
        // against zeros or against a shared value.
        assert_eq!(row.acquisition_expense, 17.0);
        assert_eq!(row.maintenance_expense, 8.0);
        assert_eq!(row.net_cash_flow, 653.0);
        assert_eq!(row.total_account_value, 500_000.0);
        assert_eq!(row.total_policy_loans, 1234.0);
        assert_eq!(row.inforce, 5.5);
        assert_eq!(row.policy_count, 6);
        assert_eq!(row.credited_rate, 0.04);
        assert_eq!(row.earned_rate, 0.045);
    }

    #[test]
    fn block_reserve_rows_sorted_one_per_basis() {
        let run_id = Uuid::new_v4();
        let r = sample_block_result();
        let mut movements = std::collections::HashMap::new();
        movements.insert(
            "statutory".to_string(),
            crate::alm::ReserveMovement {
                release: -10.0,
                accrual: 25.5,
                true_up: 0.0,
                fired: 0,
                carried: 3,
                carried_flat: 0,
                ..Default::default()
            },
        );
        let rows =
            build_block_reserve_rows(run_id, "BLK-1", r.month, &r.total_reserves, &movements);
        assert_eq!(rows.len(), 2);
        // Sorted by basis_name for determinism.
        assert_eq!(rows[0].basis_name, "gaap");
        assert_eq!(rows[0].reserve, 9_876.54);
        assert_eq!(rows[1].basis_name, "statutory");
        assert_eq!(rows[1].reserve, 12_345.67);
        assert_eq!(rows[0].month, 7);
        // reserve-carry-path FR-4/FR-5: provenance and the split ride along;
        // a basis without a movement record reads `struck`, zero-moved.
        assert_eq!(rows[1].source, "carried");
        assert_eq!(
            (rows[1].release, rows[1].accrual, rows[1].true_up),
            (-10.0, 25.5, 0.0)
        );
        assert_eq!(rows[0].source, "struck");
        assert_eq!(
            (rows[0].release, rows[0].accrual, rows[0].true_up),
            (0.0, 0.0, 0.0)
        );
    }

    #[test]
    fn block_reserve_rows_empty_map_yields_no_rows() {
        // C6: an absent basis is NOT a zero — empty map ⇒ zero rows.
        let rows = build_block_reserve_rows(
            Uuid::new_v4(),
            "BLK-1",
            0,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn block_liability_policy_count_saturates() {
        // C8: usize → u32 must saturate, never wrap.
        let run_id = Uuid::new_v4();
        let mut r = sample_block_result();
        r.policy_count = usize::MAX;
        let row = build_block_liability_row(run_id, "BLK-1", &r);
        assert_eq!(row.policy_count, u32::MAX);
    }

    // ── T-4.2: ClickhouseTraceValue serde round-trip ────────────────────
    #[test]
    fn clickhouse_trace_value_serde_round_trip() {
        let row = ClickhouseTraceValue {
            run_id: Uuid::nil(),
            engine_version: "abc123def456".to_string(),
            policy_id: "1001".to_string(),
            month: 87,
            field: "coi_charge".to_string(),
            basis: "Current".to_string(),
            phase: "DeductCoi".to_string(),
            value: 248.08,
        };
        let json = serde_json::to_string(&row).unwrap();
        let back: ClickhouseTraceValue = serde_json::from_str(&json).unwrap();
        assert_eq!(row, back);
    }

    #[test]
    fn clickhouse_trace_value_from_record_policy_scoped() {
        use actuarial_math::ProjectionBasis;
        use actuarial_math::trace::record::{CalculationRecord, CyclePhase};

        let run_id = Uuid::new_v4();
        let record = CalculationRecord::derived(
            "1001",
            87,
            "coi_charge",
            248.08,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
            "coi_charge = {nar} * {coi_rate}",
            vec![],
        );

        let row = ClickhouseTraceValue::from_record(run_id, "sha_abc", &record).unwrap();
        assert_eq!(row.policy_id, "1001");
        assert_eq!(row.month, 87);
        assert_eq!(row.field, "coi_charge");
        assert_eq!(row.basis, "Current");
        assert_eq!(row.phase, "DeductCoi");
        assert!((row.value - 248.08).abs() < 1e-9);
        assert_eq!(row.engine_version, "sha_abc");
    }

    #[test]
    fn clickhouse_trace_value_from_record_filters_block_scoped() {
        use actuarial_math::ProjectionBasis;
        use actuarial_math::trace::record::{CalculationRecord, CyclePhase};

        let run_id = Uuid::new_v4();
        let block_record = CalculationRecord::block_leaf(
            "SUL_Term",
            12,
            "earned_rate",
            0.045,
            CyclePhase::Asset,
            ProjectionBasis::Current,
        );
        // Block-scoped records have empty policy_id — should return None
        let result = ClickhouseTraceValue::from_record(run_id, "sha_abc", &block_record);
        assert!(result.is_none(), "block-scoped records should be filtered");
    }

    #[test]
    fn clickhouse_trace_value_from_record_filters_holding_scoped() {
        use actuarial_math::ProjectionBasis;
        use actuarial_math::trace::record::{CalculationRecord, CyclePhase};

        let run_id = Uuid::new_v4();
        let holding_record = CalculationRecord::holding_leaf(
            "CUSIP123",
            "SUL_Term",
            6,
            "par_value",
            1_000_000.0,
            CyclePhase::Asset,
            ProjectionBasis::Current,
        );
        let result = ClickhouseTraceValue::from_record(run_id, "sha_abc", &holding_record);
        assert!(
            result.is_none(),
            "holding-scoped records should be filtered"
        );
    }

    #[test]
    fn build_trace_value_rows_filters_block_records() {
        use actuarial_math::ProjectionBasis;
        use actuarial_math::trace::record::{CalculationRecord, CyclePhase};
        use std::collections::HashMap;

        let run_id = Uuid::new_v4();
        let mut records_map: HashMap<String, Vec<CalculationRecord>> = HashMap::new();

        // Policy-scoped record
        records_map.insert(
            "1001".to_string(),
            vec![CalculationRecord::leaf(
                "1001",
                1,
                "coi_charge",
                100.0,
                CyclePhase::DeductCoi,
                ProjectionBasis::Current,
            )],
        );
        // Block-scoped record (should be filtered out)
        records_map.insert(
            "block:BLK1".to_string(),
            vec![CalculationRecord::block_leaf(
                "BLK1",
                1,
                "earned_rate",
                0.045,
                CyclePhase::Asset,
                ProjectionBasis::Current,
            )],
        );

        let rows = build_trace_value_rows(run_id, "sha_abc", &records_map);
        assert_eq!(rows.len(), 1, "block-scoped records should be excluded");
        assert_eq!(rows[0].field, "coi_charge");
    }
}

#[cfg(test)]
mod monthly_period_capture_tests {
    use super::*;

    /// `policy_monthly_period` is the per-policy mirror of the cycle's output.
    /// Every `MonthlyPeriod` field that is a quantity must reach it.
    ///
    /// The far end of a projection is a diagnostic instrument — nobody reads
    /// year 20, but an anomaly there lands inside the reporting window a decade
    /// later, and you cannot see an anomaly in a quantity nobody wrote down.
    /// Bigger items are easier to spot than smaller ones, which argues for
    /// storing the small ones rather than against it.
    ///
    /// So this compares the two structs by their serialized field names, and a
    /// new `MonthlyPeriod` field fails here until it either reaches the row or
    /// is named below as deliberately not stored.
    #[test]
    fn the_row_mirrors_every_par_wl_detail_quantity() {
        // `par_wl` is boxed on the period and flattened into the row, so the
        // check above passes it by name; this one checks what is inside.
        let detail = serde_json::to_value(flexible_engine::output::ParWlPeriodDetail::default())
            .expect("detail serializes");
        let mut period = flexible_engine::output::fully_populated_monthly_period();
        // Every field distinct, so a column fed from the wrong field shows.
        let keys: Vec<String> = detail.as_object().unwrap().keys().cloned().collect();
        let mut as_map = serde_json::Map::new();
        for (i, k) in keys.iter().enumerate() {
            as_map.insert(k.clone(), serde_json::json!(i as f64 + 1.0));
        }
        let filled: flexible_engine::output::ParWlPeriodDetail =
            serde_json::from_value(serde_json::Value::Object(as_map.clone()))
                .expect("every detail field is a number");
        period.par_wl = Some(Box::new(filled));
        let row = serde_json::to_value(ClickhouseMonthlyPeriod::from_monthly_period(
            Uuid::nil(),
            "p1",
            "b1",
            &period,
        ))
        .expect("row serializes");
        for (k, v) in &as_map {
            let column = format!("par_wl_{k}");
            assert_eq!(
                row.get(&column),
                Some(v),
                "par WL detail '{k}' has no column '{column}' fed from it"
            );
        }
    }

    #[test]
    fn the_row_mirrors_every_policy_loan_detail_quantity() {
        // As par WL's: the boxed detail is checked field by field.
        let detail = serde_json::to_value(flexible_engine::output::LoanPeriodDetail::default())
            .expect("detail serializes");
        let mut period = flexible_engine::output::fully_populated_monthly_period();
        let keys: Vec<String> = detail.as_object().unwrap().keys().cloned().collect();
        let mut as_map = serde_json::Map::new();
        for (i, k) in keys.iter().enumerate() {
            as_map.insert(k.clone(), serde_json::json!(i as f64 + 1.0));
        }
        let filled: flexible_engine::output::LoanPeriodDetail =
            serde_json::from_value(serde_json::Value::Object(as_map.clone()))
                .expect("every detail field is a number");
        period.policy_loan = Some(Box::new(filled));
        let row = serde_json::to_value(ClickhouseMonthlyPeriod::from_monthly_period(
            Uuid::nil(),
            "p1",
            "b1",
            &period,
        ))
        .expect("row serializes");
        for (k, v) in &as_map {
            let column = format!("loan_{k}");
            assert_eq!(
                row.get(&column),
                Some(v),
                "loan detail '{k}' has no column '{column}' fed from it"
            );
        }
    }

    #[test]
    fn the_row_mirrors_every_monthly_period_quantity() {
        // A fully-populated period, not `default()`. Six fields carry
        // `skip_serializing_if` and are empty at default, so a `default()`
        // fixture made them invisible to this check — which is how
        // `expenses_by_category` reached master unmirrored.
        let period = flexible_engine::output::fully_populated_monthly_period();
        let mp = serde_json::to_value(&period).expect("MonthlyPeriod serializes");
        let row = serde_json::to_value(ClickhouseMonthlyPeriod::from_monthly_period(
            Uuid::nil(),
            "p1",
            "b1",
            &period,
        ))
        .expect("row serializes");

        // Not stored, each for a reason. `month` IS stored (part of the key).
        let deliberately_absent: &[(&str, &str)] = &[
            (
                "reserves",
                "grouped: its own narrow table, because reserves fire at the valuation \
                 cadence and an absent row is not a zero",
            ),
            (
                "bucket_detail",
                "nested per-bucket IUL detail, carried on the period snapshot",
            ),
            (
                "shadow_account_values",
                "a vector of NLG shadow accounts, not one quantity",
            ),
            (
                "cg_detail",
                "nested CG waterfall, stored as cg_detail rows in policy_reserve_breakdown",
            ),
            (
                "snapshot",
                "a nested record with its own table, policy_snapshots",
            ),
            (
                "par_wl",
                "par WL's detail, flattened into par_wl_* columns; \
                 the_row_mirrors_every_par_wl_detail_quantity checks each",
            ),
            (
                "policy_loan",
                "the whole-life loan's detail, flattened into loan_* columns; \
                 the_row_mirrors_every_policy_loan_detail_quantity checks each",
            ),
            (
                "realized_decrement",
                "internal ALM/reconciliation discrete decrement classifier, \
                 not a policy_monthly_period column",
            ),
        ];

        let row_fields: Vec<&String> = row.as_object().unwrap().keys().collect();
        let missing: Vec<&String> = mp
            .as_object()
            .unwrap()
            .keys()
            .filter(|f| {
                !row_fields.contains(f)
                    && !deliberately_absent
                        .iter()
                        .any(|(name, _)| *name == f.as_str())
            })
            .collect();

        assert!(
            missing.is_empty(),
            "MonthlyPeriod quantities with no home in policy_monthly_period: {missing:?}\n\
             Add each to ClickhouseMonthlyPeriod (plus a migration), or name it in \
             `deliberately_absent` with the reason it is not stored."
        );
    }

    /// The four that migration 20 added carry their values, not zeros. A column
    /// that exists and is never populated is the same defect wearing a schema.
    #[test]
    fn migration_20_fields_carry_their_values() {
        let mp = MonthlyPeriod {
            acquisition_expense: 17.5,
            maintenance_expense: 8.25,
            lapse_prevention_gap: 44.0,
            premium_suspended_share: 0.5,
            ..Default::default()
        };
        let row = ClickhouseMonthlyPeriod::from_monthly_period(Uuid::nil(), "p1", "b1", &mp);
        assert_eq!(row.acquisition_expense, 17.5);
        assert_eq!(row.maintenance_expense, 8.25);
        assert_eq!(row.lapse_prevention_gap, 44.0);
        assert_eq!(row.premium_suspended_share, 0.5);
    }

    /// The gap is the uncapped want and the top-up is what was applied; storing
    /// only the top-up hides the shortfall when the cap binds.
    #[test]
    fn the_gap_and_the_top_up_are_stored_separately() {
        let mp = MonthlyPeriod {
            lapse_prevention_gap: 100.0,
            lapse_prevention_top_up: 60.0,
            ..Default::default()
        };
        let row = ClickhouseMonthlyPeriod::from_monthly_period(Uuid::nil(), "p1", "b1", &mp);
        assert_eq!(
            row.lapse_prevention_gap - row.lapse_prevention_top_up,
            40.0,
            "the shortfall is recoverable only because both are stored"
        );
    }

    #[test]
    fn clickhouse_client_new_selects_projections_database() {
        let client = ClickhouseClientImpl::new("http://localhost:8123", "default", "secret");
        assert_eq!(client.config().database, "projections");
    }

    #[test]
    fn clickhouse_column_contracts_match_row_structs_and_types() {
        use actuarial_math::product::ProjectionItem;
        use std::collections::{BTreeMap, HashMap, HashSet};

        trait ClickhouseRustType {
            fn matches_ch_type(ch_type: &str, nullable: bool) -> bool;
        }
        impl ClickhouseRustType for Uuid {
            fn matches_ch_type(ch_type: &str, nullable: bool) -> bool {
                ch_type == "UUID" && !nullable
            }
        }
        impl ClickhouseRustType for String {
            fn matches_ch_type(ch_type: &str, nullable: bool) -> bool {
                (ch_type == "String" || ch_type == "LowCardinality(String)") && !nullable
            }
        }
        impl ClickhouseRustType for u32 {
            fn matches_ch_type(ch_type: &str, nullable: bool) -> bool {
                ch_type == "UInt32" && !nullable
            }
        }
        impl ClickhouseRustType for u8 {
            fn matches_ch_type(ch_type: &str, nullable: bool) -> bool {
                ch_type == "UInt8" && !nullable
            }
        }
        impl ClickhouseRustType for f64 {
            fn matches_ch_type(ch_type: &str, nullable: bool) -> bool {
                ch_type == "Float64" && !nullable
            }
        }
        impl ClickhouseRustType for BTreeMap<String, f64> {
            fn matches_ch_type(ch_type: &str, nullable: bool) -> bool {
                ch_type == "Map(String, Float64)" && !nullable
            }
        }
        fn assert_field<T: ClickhouseRustType>(
            by_name: &HashMap<&str, &ClickhouseColumnContract>,
            name: &str,
            _val: &T,
        ) {
            let c = by_name
                .get(name)
                .unwrap_or_else(|| panic!("missing contract entry for column `{name}`"));
            assert!(
                T::matches_ch_type(&c.ch_type, c.nullable),
                "column `{name}` type mismatch: ch_type={}, nullable={}",
                c.ch_type,
                c.nullable
            );
        }

        let contracts = clickhouse_table_contracts();

        // 1. ClickhouseMonthlyPeriod — exhaustive `..`-free destructure + serde key bijection.
        let sample_mp = ClickhouseMonthlyPeriod::from_monthly_period(
            Uuid::nil(),
            "p1",
            "b1",
            &flexible_engine::output::fully_populated_monthly_period(),
        );
        let mp_keys: HashSet<String> = serde_json::to_value(&sample_mp)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let mut mp_map = HashMap::new();
        for c in &contracts.policy_monthly_period {
            assert!(
                mp_map.insert(c.name.as_str(), c).is_none(),
                "duplicate policy_monthly_period contract column `{}`",
                c.name
            );
        }
        assert_eq!(
            mp_map
                .keys()
                .map(|s| (*s).to_string())
                .collect::<HashSet<_>>(),
            mp_keys,
            "policy_monthly_period contract must match serialized struct fields 1-to-1"
        );
        macro_rules! check_mp_fields {
            ($val:expr, $( $f:ident ),+ $(,)?) => {{
                let ClickhouseMonthlyPeriod { $( $f ),+ } = $val;
                $( assert_field(&mp_map, stringify!($f), &$f); )+
            }};
        }
        check_mp_fields!(
            sample_mp,
            run_id,
            policy_id,
            block_id,
            month,
            bom_account_value,
            bom_inforce,
            premium,
            coi_charge,
            coi_charge_shortfall,
            expense_charges,
            expense_charges_shortfall,
            uncollectable_charges,
            uncollectable_charges_collected,
            gmdb_fee,
            glwb_fee,
            glwb_payment,
            gmab_fee,
            gmmb_fee,
            gmib_fee,
            gmab_topup,
            gmib_payment,
            interest_credited,
            death_benefit,
            death_claims,
            surrender_value,
            surrender_benefits,
            eom_account_value,
            eom_inforce,
            mortality_rate,
            lapse_rate,
            av_released_at_death,
            av_released_at_lapse,
            av_released_at_maturity,
            present_value,
            nlg_active,
            loan_balance,
            loan_interest,
            overloan,
            maturity_benefit,
            withdrawal_amount,
            withdrawal_surrender_charge,
            withdrawal_fee,
            tax_7702_qualifies,
            tax_7702_limit,
            tax_7702_actual,
            tax_7702_excess,
            premium_refund,
            cvat_db_increase,
            lapse_prevention_top_up,
            acquisition_expense,
            maintenance_expense,
            lapse_prevention_gap,
            premium_suspended_share,
            expenses_by_category,
            commissions_by_category,
            premium_from_fund,
            guaranteed_cash_value,
            premium_to_fund,
            uncollected_fund_charges,
            dividend_paid_cash,
            dividend_to_deposit,
            dividend_to_pua,
            dividend_to_oyt,
            deposit_paid,
            par_wl_dividend_cash_at_anniversary,
            par_wl_dividend_at_death,
            par_wl_dividend_at_maturity,
            par_wl_dividend_to_premium_reduction,
            par_wl_dividend_to_accumulate,
            par_wl_deposit_paid_at_death,
            par_wl_deposit_paid_at_lapse,
            par_wl_deposit_paid_at_maturity,
            par_wl_pua_face_bought,
            par_wl_oyt_bought,
            par_wl_interest_component,
            par_wl_mortality_component,
            par_wl_expense_component,
            par_wl_interest_component_floored,
            par_wl_mortality_component_floored,
            par_wl_expense_component_floored,
            par_wl_expected_expense,
            par_wl_scale_interest_rate,
            par_wl_scale_expense_per_unit,
            par_wl_pua_face_in_force,
            par_wl_pua_cash_value,
            par_wl_oyt_in_force,
            par_wl_reserve_pua,
            par_wl_reserve_oyt,
            par_wl_dividend_liability,
            loan_advanced,
            loan_repaid,
            loan_released_at_death,
            loan_released_at_surrender,
            loan_released_at_maturity,
            loan_loss,
            loan_principal,
            loan_capitalised_interest,
            loan_accrued_interest,
            loan_value,
            loan_target,
            loan_overloan_surrender_benefit,
        );

        // Every ProjectionItem::ALL entry must map to its source_field() column with accounting metadata.
        for &item in ProjectionItem::ALL {
            let col = mp_map.get(item.source_field()).unwrap_or_else(|| {
                panic!(
                    "ProjectionItem `{}` source_field `{}` missing from policy_monthly_period contract",
                    item.field_name(),
                    item.source_field()
                )
            });
            assert!(
                col.accounting.iter().any(|a| a.item == item.field_name()),
                "column `{}` missing accounting entry for `{}`",
                col.name,
                item.field_name()
            );
        }
        assert_eq!(mp_map["premium"].accounting.len(), 2);
        assert!(mp_map["bom_account_value"].accounting.is_empty());

        // 2. ClickhouseBlockReserve — exhaustive `..`-free destructure + serde key bijection.
        let sample_br = ClickhouseBlockReserve {
            run_id: Uuid::nil(),
            block_id: "b1".into(),
            month: 1,
            basis_name: "statutory".into(),
            reserve: 1.0,
            source: "fired".into(),
            release: 0.0,
            accrual: 0.0,
            true_up: 1.0,
            model_tier: "full_engine".into(),
        };
        let br_keys: HashSet<String> = serde_json::to_value(&sample_br)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let mut br_map = HashMap::new();
        for c in &contracts.block_reserve_monthly {
            assert!(br_map.insert(c.name.as_str(), c).is_none());
        }
        assert_eq!(
            br_map
                .keys()
                .map(|s| (*s).to_string())
                .collect::<HashSet<_>>(),
            br_keys
        );
        let ClickhouseBlockReserve {
            run_id,
            block_id,
            month,
            basis_name,
            reserve,
            source,
            release,
            accrual,
            true_up,
            model_tier,
        } = sample_br;
        assert_field(&br_map, "run_id", &run_id);
        assert_field(&br_map, "block_id", &block_id);
        assert_field(&br_map, "month", &month);
        assert_field(&br_map, "basis_name", &basis_name);
        assert_field(&br_map, "reserve", &reserve);
        assert_field(&br_map, "source", &source);
        assert_field(&br_map, "release", &release);
        assert_field(&br_map, "accrual", &accrual);
        assert_field(&br_map, "true_up", &true_up);
        assert_field(&br_map, "model_tier", &model_tier);
    }
}
