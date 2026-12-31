//! Program direction-change detection for the ALM orchestrator.
//!
//! An opt-in [`AlmEventHandler`] that watches a handful of per-block
//! signals — reserves, account value, earned rate, and premium cash flow
//! — and emits a [`DirectionChange`] whenever a signal moves more than
//! the configured threshold between consecutive observations.
//!
//! The baseline is a simple rolling window of **one previous observation
//! per block per signal**. Month 0 seeds the baseline without emitting
//! — you need two observations before a "change" is meaningful.
//!
//! The detector is entirely passive: it records to a [`DiagnosticCollector`]
//! and, if given one, pushes a JSON-lines `direction_change` event to a
//! trait-object "emitter" so it can be wired up without the ALM layer
//! depending on the `rips-engine` binary's progress writer.
//!
//! # Scope
//!
//! This is the lightweight, immediately useful half of the proposal in
//! `docs/error_and_warning_logging.md`. Persistent storage
//! (`projection_errors` table), cross-run pattern analysis, and recurring
//! error fingerprinting remain **not implemented yet** — see the doc for
//! the deferred list.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::events::{AlmEvent, AlmEventHandler};
use crate::diagnostics::{
    Component, Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

// ============================================================================
// Thresholds
// ============================================================================

/// Relative-change thresholds that trigger a direction-change record.
///
/// All values are **relative** (`abs((new - prev) / prev)`). Defaults
/// come from `docs/error_and_warning_logging.md`.
#[derive(Debug, Clone, Copy)]
pub struct DirectionChangeThresholds {
    /// Relative change in a single reserve basis.
    pub reserve_change: f64,
    /// Relative change in aggregate premiums received for the block.
    pub premium_variance: f64,
    /// Relative drop in aggregate account value. Only flags drops
    /// (growth in AV is not interesting for this signal).
    pub account_value_drop: f64,
    /// Relative change in the annualized earned rate. Rate-relative
    /// instead of basis-points-absolute so the threshold scales with
    /// the prevailing rate regime.
    pub earned_rate_swing: f64,
}

impl Default for DirectionChangeThresholds {
    fn default() -> Self {
        Self {
            reserve_change: 0.20,
            premium_variance: 0.15,
            account_value_drop: 0.50,
            earned_rate_swing: 0.25,
        }
    }
}

// ============================================================================
// DirectionChange
// ============================================================================

/// A single detected direction change. Ownership is flat so the type is
/// cheap to clone into both the diagnostic collector and the progress
/// event emitter.
#[derive(Debug, Clone, PartialEq)]
pub enum DirectionChange {
    /// A reserve basis jumped month-over-month beyond `reserve_change`.
    UnexpectedReserveJump {
        block_id: String,
        month: u32,
        basis_name: String,
        expected: f64,
        actual: f64,
        percentage_change: f64,
    },
    /// Aggregate block account value dropped by more than
    /// `account_value_drop`.
    AccountValueCollapse {
        block_id: String,
        month: u32,
        prev_av: f64,
        new_av: f64,
        percentage_change: f64,
    },
    /// Annualized earned rate swung by more than `earned_rate_swing`.
    EarnedRateSwing {
        block_id: String,
        month: u32,
        prev_rate: f64,
        new_rate: f64,
        /// Relative magnitude `abs((new - prev) / prev)`.
        percentage_change: f64,
    },
    /// Premium cash flow shifted by more than `premium_variance`.
    MassivePremiumShift {
        block_id: String,
        month: u32,
        prev_premium: f64,
        new_premium: f64,
        percentage_change: f64,
    },
    /// An assumption fallback was triggered at a call site that chose to
    /// report it. Not emitted by the detector itself — this is the
    /// public hook reserved for future use.
    AssumptionFallbackTriggered {
        block_id: String,
        policy_id: String,
        original: String,
        fallback: String,
        reason: String,
    },
}

impl DirectionChange {
    /// Short `snake_case` kind discriminator used on the wire.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnexpectedReserveJump { .. } => "reserve_jump",
            Self::AccountValueCollapse { .. } => "av_collapse",
            Self::EarnedRateSwing { .. } => "earned_rate_swing",
            Self::MassivePremiumShift { .. } => "premium_shift",
            Self::AssumptionFallbackTriggered { .. } => "assumption_fallback",
        }
    }

    /// Block identifier the change was observed on.
    pub fn block_id(&self) -> &str {
        match self {
            Self::UnexpectedReserveJump { block_id, .. }
            | Self::AccountValueCollapse { block_id, .. }
            | Self::EarnedRateSwing { block_id, .. }
            | Self::MassivePremiumShift { block_id, .. }
            | Self::AssumptionFallbackTriggered { block_id, .. } => block_id,
        }
    }

    /// Month index for the change (0 if not applicable — fallbacks).
    pub fn month(&self) -> u32 {
        match self {
            Self::UnexpectedReserveJump { month, .. }
            | Self::AccountValueCollapse { month, .. }
            | Self::EarnedRateSwing { month, .. }
            | Self::MassivePremiumShift { month, .. } => *month,
            Self::AssumptionFallbackTriggered { .. } => 0,
        }
    }

    /// Relative magnitude of the change, or 0 for fallback variants.
    pub fn percentage_change(&self) -> f64 {
        match self {
            Self::UnexpectedReserveJump {
                percentage_change, ..
            }
            | Self::AccountValueCollapse {
                percentage_change, ..
            }
            | Self::EarnedRateSwing {
                percentage_change, ..
            }
            | Self::MassivePremiumShift {
                percentage_change, ..
            } => *percentage_change,
            Self::AssumptionFallbackTriggered { .. } => 0.0,
        }
    }

    /// One-line description suitable for rendering on a dashboard.
    pub fn detail(&self) -> String {
        match self {
            Self::UnexpectedReserveJump {
                basis_name,
                expected,
                actual,
                percentage_change,
                ..
            } => format!(
                "reserve '{basis_name}' moved {:+.1}% ({expected:.2} → {actual:.2})",
                percentage_change * 100.0
            ),
            Self::AccountValueCollapse {
                prev_av,
                new_av,
                percentage_change,
                ..
            } => format!(
                "account value dropped {:.1}% ({prev_av:.2} → {new_av:.2})",
                percentage_change * 100.0
            ),
            Self::EarnedRateSwing {
                prev_rate,
                new_rate,
                percentage_change,
                ..
            } => format!(
                "earned rate swung {:.1}% ({prev_rate:.4} → {new_rate:.4})",
                percentage_change * 100.0
            ),
            Self::MassivePremiumShift {
                prev_premium,
                new_premium,
                percentage_change,
                ..
            } => format!(
                "premium cash flow moved {:+.1}% ({prev_premium:.2} → {new_premium:.2})",
                percentage_change * 100.0
            ),
            Self::AssumptionFallbackTriggered {
                original,
                fallback,
                reason,
                ..
            } => format!("assumption '{original}' fell back to '{fallback}': {reason}"),
        }
    }
}

// ============================================================================
// Per-block baseline
// ============================================================================

#[derive(Debug, Default, Clone)]
struct BlockBaseline {
    /// Previous observed reserve, by basis name.
    last_reserves: HashMap<String, f64>,
    /// Previous account value. `None` before the first observation.
    last_account_value: Option<f64>,
    /// Previous annualized earned rate.
    last_earned_rate: Option<f64>,
    /// Previous aggregate premium received.
    last_premium: Option<f64>,
}

// ============================================================================
// Progress emitter adapter
// ============================================================================

/// Sink for direction-change events. Kept as a trait object so
/// `insurance-core` doesn't have to depend on the `rips-engine` binary's
/// `ProgressWriter`.
pub trait DirectionChangeEmitter: Send + Sync {
    fn emit(&self, change: &DirectionChange);
}

/// Emitter that does nothing — used in tests and when no emitter is wired.
pub struct NoopEmitter;

impl DirectionChangeEmitter for NoopEmitter {
    fn emit(&self, _change: &DirectionChange) {}
}

// ============================================================================
// Detector
// ============================================================================

/// Opt-in [`AlmEventHandler`] that watches for direction changes.
///
/// Clone-shares state via `Arc<Mutex<...>>`, consistent with
/// [`DiagnosticCollector`].
#[derive(Clone)]
pub struct DirectionChangeDetector {
    thresholds: DirectionChangeThresholds,
    baselines: Arc<Mutex<HashMap<String, BlockBaseline>>>,
    diagnostics: DiagnosticCollector,
    emitter: Arc<dyn DirectionChangeEmitter>,
}

impl DirectionChangeDetector {
    /// Create a detector with a diagnostic collector only (no progress
    /// wire emission).
    pub fn new(thresholds: DirectionChangeThresholds, diagnostics: DiagnosticCollector) -> Self {
        Self {
            thresholds,
            baselines: Arc::new(Mutex::new(HashMap::new())),
            diagnostics,
            emitter: Arc::new(NoopEmitter),
        }
    }

    /// Create a detector that also emits each change via the given emitter.
    pub fn with_emitter(
        thresholds: DirectionChangeThresholds,
        diagnostics: DiagnosticCollector,
        emitter: Arc<dyn DirectionChangeEmitter>,
    ) -> Self {
        Self {
            thresholds,
            baselines: Arc::new(Mutex::new(HashMap::new())),
            diagnostics,
            emitter,
        }
    }

    /// Dispatch one detected change: record a diagnostic and call the emitter.
    fn dispatch(&self, change: DirectionChange) {
        let ctx = DiagnosticContext {
            component: Some(Component::AlmOrchestrator),
            block_id: Some(change.block_id().to_string()),
            month: Some(change.month()),
            ..Default::default()
        };
        self.diagnostics.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::DirectionChange,
            context: ctx,
            message: format!("[{}] {}", change.kind(), change.detail()),
        });
        self.emitter.emit(&change);
    }

    /// Compare a new reserve map against the stored baseline; emit and
    /// update. Skips emission on the very first observation for a given
    /// (block, basis) pair.
    fn check_reserves(&self, block_id: &str, month: u32, reserves: &HashMap<String, f64>) {
        let mut pending: Vec<DirectionChange> = Vec::new();
        {
            let mut baselines = self.baselines.lock().expect("baseline lock poisoned");
            let baseline = baselines.entry(block_id.to_string()).or_default();

            for (basis_name, &actual) in reserves {
                if let Some(&expected) = baseline.last_reserves.get(basis_name)
                    && let Some(pc) = relative_change(expected, actual)
                    && pc.abs() >= self.thresholds.reserve_change
                {
                    pending.push(DirectionChange::UnexpectedReserveJump {
                        block_id: block_id.to_string(),
                        month,
                        basis_name: basis_name.clone(),
                        expected,
                        actual,
                        percentage_change: pc,
                    });
                }
                baseline.last_reserves.insert(basis_name.clone(), actual);
            }
        }

        for change in pending {
            self.dispatch(change);
        }
    }

    /// Compare AV / earned rate / premium against the baseline and update.
    fn check_block_month(
        &self,
        block_id: &str,
        month: u32,
        account_value: f64,
        earned_rate: f64,
        premium: f64,
    ) {
        let mut baselines = self.baselines.lock().expect("baseline lock poisoned");
        let baseline = baselines.entry(block_id.to_string()).or_default();

        let prev_av = baseline.last_account_value;
        let prev_rate = baseline.last_earned_rate;
        let prev_premium = baseline.last_premium;

        // Update baseline first, then release lock, then dispatch.
        baseline.last_account_value = Some(account_value);
        baseline.last_earned_rate = Some(earned_rate);
        baseline.last_premium = Some(premium);
        drop(baselines);

        if let Some(prev) = prev_av
            && let Some(pc) = relative_change(prev, account_value)
        {
            // Only flag drops, not growth — growth isn't a surprise worth paging on.
            if pc < 0.0 && pc.abs() >= self.thresholds.account_value_drop {
                self.dispatch(DirectionChange::AccountValueCollapse {
                    block_id: block_id.to_string(),
                    month,
                    prev_av: prev,
                    new_av: account_value,
                    percentage_change: pc.abs(),
                });
            }
        }

        if let Some(prev) = prev_rate
            && let Some(pc) = relative_change(prev, earned_rate)
            && pc.abs() >= self.thresholds.earned_rate_swing
        {
            self.dispatch(DirectionChange::EarnedRateSwing {
                block_id: block_id.to_string(),
                month,
                prev_rate: prev,
                new_rate: earned_rate,
                percentage_change: pc.abs(),
            });
        }

        if let Some(prev) = prev_premium
            && let Some(pc) = relative_change(prev, premium)
            && pc.abs() >= self.thresholds.premium_variance
        {
            self.dispatch(DirectionChange::MassivePremiumShift {
                block_id: block_id.to_string(),
                month,
                prev_premium: prev,
                new_premium: premium,
                percentage_change: pc,
            });
        }
    }
}

impl AlmEventHandler for DirectionChangeDetector {
    fn wants(&self, kind: super::events::AlmEventKind) -> bool {
        use super::events::AlmEventKind;
        matches!(
            kind,
            AlmEventKind::RunStarted
                | AlmEventKind::ReservesComputed
                | AlmEventKind::BlockMonthCompleted
        )
    }

    fn on_event(&self, event: &AlmEvent) {
        match event {
            AlmEvent::RunStarted { .. } => {
                if let Ok(mut b) = self.baselines.lock() {
                    b.clear();
                }
            }
            AlmEvent::ReservesComputed {
                block_id,
                month,
                reserves,
            } => {
                self.check_reserves(block_id, *month, reserves);
            }
            AlmEvent::BlockMonthCompleted { block_id, result } => {
                self.check_block_month(
                    block_id,
                    result.month,
                    result.total_account_value,
                    result.earned_rate,
                    result.cash_flows.premiums_received,
                );
            }
            _ => {}
        }
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Relative change `(new - prev) / prev`. Returns `None` when the
/// previous value is zero (or non-finite) and the ratio would be
/// undefined — the detector treats such transitions as "no signal" rather
/// than emitting an infinite percentage. A non-finite `new` also
/// short-circuits to `None` so the detector never forwards NaN/Inf.
fn relative_change(prev: f64, new: f64) -> Option<f64> {
    if !prev.is_finite() || !new.is_finite() || prev == 0.0 {
        return None;
    }
    Some((new - prev) / prev)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::types::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};

    fn block_month(
        block_id: &str,
        month: u32,
        av: f64,
        earned_rate: f64,
        premium: f64,
    ) -> AlmEvent {
        AlmEvent::BlockMonthCompleted {
            block_id: block_id.to_string(),
            result: Box::new(MonthlyBlockResult {
                reserve_movements: Default::default(),
                by_product: Default::default(),
                month,
                credited_rate: 0.04,
                earned_rate,
                cash_flows: BlockCashFlows {
                    premiums_received: premium,
                    death_claims_paid: 0.0,
                    surrender_benefits_paid: 0.0,
                    maturity_benefits_paid: 0.0,
                    expenses_paid: 0.0,
                    policy_charges_deducted: 0.0,
                    acquisition_expense: 0.0,
                    maintenance_expense: 0.0,
                    net_cash_flow: premium,
                    items: Default::default(),
                },
                ending_asset_portfolio: AssetPortfolio::new(av),
                total_account_value: av,
                total_reserves: HashMap::new(),
                total_policy_loans: 0.0,
                policy_count: 0,
                total_eom_inforce: 0.0,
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
            }),
        }
    }

    fn reserves_event(block_id: &str, month: u32, pairs: &[(&str, f64)]) -> AlmEvent {
        AlmEvent::ReservesComputed {
            block_id: block_id.to_string(),
            month,
            reserves: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect::<HashMap<_, _>>(),
        }
    }

    #[test]
    fn month_zero_seeds_baseline_without_emitting() {
        let collector = DiagnosticCollector::new();
        let detector =
            DirectionChangeDetector::new(DirectionChangeThresholds::default(), collector.clone());

        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 10_000.0));
        detector.on_event(&reserves_event("b0", 0, &[("statutory", 500_000.0)]));

        assert_eq!(collector.count(), 0);
    }

    #[test]
    fn reserve_jump_above_threshold_records_diagnostic() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                reserve_change: 0.20,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        detector.on_event(&reserves_event("b0", 0, &[("statutory", 500_000.0)]));
        // +30% jump
        detector.on_event(&reserves_event("b0", 1, &[("statutory", 650_000.0)]));

        assert_eq!(collector.count(), 1);
        let snap = collector.snapshot();
        assert_eq!(snap[0].category, DiagnosticCategory::DirectionChange);
        assert_eq!(snap[0].context.block_id.as_deref(), Some("b0"));
        assert_eq!(snap[0].context.month, Some(1));
    }

    #[test]
    fn reserve_change_below_threshold_is_quiet() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                reserve_change: 0.20,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        detector.on_event(&reserves_event("b0", 0, &[("statutory", 500_000.0)]));
        // +5% (under 20%)
        detector.on_event(&reserves_event("b0", 1, &[("statutory", 525_000.0)]));

        assert_eq!(collector.count(), 0);
    }

    #[test]
    fn av_collapse_only_flags_drops() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                account_value_drop: 0.50,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        // First: seed at 1M.
        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 10_000.0));
        // Second: doubles (growth of 100%) — should NOT fire (growth not interesting).
        detector.on_event(&block_month("b0", 1, 2_000_000.0, 0.04, 10_000.0));

        assert_eq!(collector.count(), 0);

        // Third: crashes to 500k — −75% from the 2M baseline, above 50%.
        detector.on_event(&block_month("b0", 2, 500_000.0, 0.04, 10_000.0));
        assert_eq!(collector.count(), 1);
    }

    #[test]
    fn av_drop_below_threshold_is_quiet() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                account_value_drop: 0.50,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 10_000.0));
        // 20% drop — under 50%
        detector.on_event(&block_month("b0", 1, 800_000.0, 0.04, 10_000.0));

        assert_eq!(collector.count(), 0);
    }

    #[test]
    fn earned_rate_swing_records() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                earned_rate_swing: 0.25,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 0.0));
        // 4% → 6% is +50% relative
        detector.on_event(&block_month("b0", 1, 1_000_000.0, 0.06, 0.0));

        assert_eq!(collector.count(), 1);
    }

    #[test]
    fn earned_rate_swing_under_threshold_is_quiet() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                earned_rate_swing: 0.25,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 0.0));
        // 4% → 4.5% is +12.5% relative
        detector.on_event(&block_month("b0", 1, 1_000_000.0, 0.045, 0.0));

        assert_eq!(collector.count(), 0);
    }

    #[test]
    fn premium_shift_records() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                premium_variance: 0.15,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 10_000.0));
        // +30%
        detector.on_event(&block_month("b0", 1, 1_000_000.0, 0.04, 13_000.0));

        assert_eq!(collector.count(), 1);
    }

    #[test]
    fn premium_shift_below_threshold_is_quiet() {
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::new(
            DirectionChangeThresholds {
                premium_variance: 0.15,
                ..DirectionChangeThresholds::default()
            },
            collector.clone(),
        );

        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 10_000.0));
        // +5%
        detector.on_event(&block_month("b0", 1, 1_000_000.0, 0.04, 10_500.0));

        assert_eq!(collector.count(), 0);
    }

    #[test]
    fn emitter_receives_each_change() {
        struct CountingEmitter {
            count: std::sync::atomic::AtomicUsize,
        }
        impl DirectionChangeEmitter for CountingEmitter {
            fn emit(&self, _c: &DirectionChange) {
                self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let emitter = Arc::new(CountingEmitter {
            count: std::sync::atomic::AtomicUsize::new(0),
        });
        let collector = DiagnosticCollector::new();
        let detector = DirectionChangeDetector::with_emitter(
            DirectionChangeThresholds::default(),
            collector.clone(),
            emitter.clone(),
        );

        detector.on_event(&block_month("b0", 0, 1_000_000.0, 0.04, 10_000.0));
        // 5x jump in premium (>15%)
        detector.on_event(&block_month("b0", 1, 1_000_000.0, 0.04, 50_000.0));

        assert_eq!(collector.count(), 1);
        assert_eq!(emitter.count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn parallel_dispatch_is_thread_safe() {
        use rayon::prelude::*;

        let collector = DiagnosticCollector::new();
        let detector =
            DirectionChangeDetector::new(DirectionChangeThresholds::default(), collector.clone());

        // First pass: seed all 50 blocks at month 0 — no emissions.
        (0..50usize).into_par_iter().for_each(|i| {
            let bid = format!("b{i}");
            detector.on_event(&block_month(&bid, 0, 1_000_000.0, 0.04, 10_000.0));
        });
        assert_eq!(collector.count(), 0);

        // Second pass: every block gets a 5x premium jump. Each event
        // must fire exactly once; the per-block mutex must not double-count
        // or deadlock under parallel fan-out.
        (0..50usize).into_par_iter().for_each(|i| {
            let bid = format!("b{i}");
            detector.on_event(&block_month(&bid, 1, 1_000_000.0, 0.04, 50_000.0));
        });

        assert_eq!(collector.count(), 50);
    }

    #[test]
    fn relative_change_handles_zero_and_nonfinite() {
        assert!(relative_change(0.0, 100.0).is_none());
        assert!(relative_change(100.0, f64::NAN).is_none());
        assert!(relative_change(f64::INFINITY, 100.0).is_none());
        assert_eq!(relative_change(100.0, 150.0), Some(0.5));
        assert_eq!(relative_change(100.0, 50.0), Some(-0.5));
    }

    #[test]
    fn independent_blocks_do_not_interfere() {
        let collector = DiagnosticCollector::new();
        let detector =
            DirectionChangeDetector::new(DirectionChangeThresholds::default(), collector.clone());

        detector.on_event(&reserves_event("b0", 0, &[("statutory", 100.0)]));
        detector.on_event(&reserves_event("b1", 0, &[("statutory", 100.0)]));
        // b0 jumps, b1 stays flat
        detector.on_event(&reserves_event("b0", 1, &[("statutory", 200.0)]));
        detector.on_event(&reserves_event("b1", 1, &[("statutory", 101.0)]));

        assert_eq!(collector.count(), 1);
        let snap = collector.snapshot();
        assert_eq!(snap[0].context.block_id.as_deref(), Some("b0"));
    }
}
