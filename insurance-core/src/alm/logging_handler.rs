//! Built-in logging handler for ALM events.
//!
//! Provides a ready-to-use `AlmEventHandler` implementation that emits
//! structured tracing events. Quiet mode emits run/month events at info
//! level; verbose mode adds block-level events at debug level.
//!
//! **Important**: Uses `tracing` (which writes to stderr) instead of
//! `println!` to avoid polluting the stdout JSON-lines IPC channel.

use std::sync::atomic::{AtomicU64, Ordering};

use super::events::{AlmEvent, AlmEventHandler, AlmEventKind};

/// A logging handler that emits ALM events via the `tracing` crate.
///
/// In quiet mode (default), only run-level and month-level events are emitted
/// at `info` level. In verbose mode, block-level events are emitted at `debug`
/// level. The `RUST_LOG` env filter controls final output.
///
/// Tracks total event count via `AtomicU64` and logs a summary at `RunCompleted`.
pub struct LoggingHandler {
    verbose: bool,
    event_count: AtomicU64,
}

impl LoggingHandler {
    /// Create a quiet logging handler (run/month level events only).
    pub fn new() -> Self {
        Self {
            verbose: false,
            event_count: AtomicU64::new(0),
        }
    }

    /// Create a verbose logging handler (includes block-level events).
    pub fn verbose() -> Self {
        Self {
            verbose: true,
            event_count: AtomicU64::new(0),
        }
    }

    /// Returns the total number of events received.
    pub fn event_count(&self) -> u64 {
        self.event_count.load(Ordering::Relaxed)
    }
}

impl Default for LoggingHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl AlmEventHandler for LoggingHandler {
    fn wants(&self, kind: AlmEventKind) -> bool {
        self.verbose
            || matches!(
                kind,
                AlmEventKind::ValidationCompleted
                    | AlmEventKind::RunStarted
                    | AlmEventKind::MonthStarted
                    | AlmEventKind::MonthCompleted
                    | AlmEventKind::RunCompleted
            )
    }

    fn on_event(&self, event: &AlmEvent) {
        self.event_count.fetch_add(1, Ordering::Relaxed);

        match event {
            AlmEvent::ValidationCompleted {
                total_inforce,
                active_product_keys,
                warnings,
            } => {
                tracing::info!(
                    total_inforce,
                    active_product_keys,
                    warnings,
                    "ALM validation passed",
                );
            }
            AlmEvent::RunStarted {
                projection_months,
                block_count,
                seed_credited_rate,
            } => {
                tracing::info!(
                    projection_months,
                    block_count,
                    seed_credited_rate_pct = seed_credited_rate * 100.0,
                    "ALM run started",
                );
            }
            AlmEvent::MonthStarted { month } => {
                tracing::info!(month, "ALM month started");
            }
            AlmEvent::CreditedRateDetermined {
                block_id,
                month,
                credited_rate,
            } => {
                if self.verbose {
                    tracing::debug!(
                        block_id,
                        month,
                        credited_rate_pct = credited_rate * 100.0,
                        "credited rate determined",
                    );
                }
            }
            AlmEvent::LiabilitiesStepped {
                block_id,
                month,
                policies_stepped,
                inforce_count,
            } => {
                if self.verbose {
                    tracing::debug!(
                        block_id,
                        month,
                        policies_stepped,
                        inforce_count,
                        "liabilities stepped",
                    );
                }
            }
            AlmEvent::CashFlowsProcessed {
                block_id,
                month,
                cash_flows,
            } => {
                if self.verbose {
                    tracing::debug!(
                        block_id,
                        month,
                        net_cash_flow = cash_flows.net_cash_flow,
                        "cash flows processed",
                    );
                }
            }
            AlmEvent::ValuationCompleted {
                block_id,
                month,
                portfolio,
            } => {
                if self.verbose {
                    tracing::debug!(
                        block_id,
                        month,
                        market_value = portfolio.market_value,
                        book_value = portfolio.book_value,
                        "valuation completed",
                    );
                }
            }
            AlmEvent::ReservesComputed {
                block_id,
                month,
                reserves,
            } => {
                if self.verbose {
                    let summary: Vec<String> = reserves
                        .iter()
                        .map(|(basis, val)| format!("{}={:.2}", basis, val))
                        .collect();
                    tracing::debug!(
                        block_id,
                        month,
                        reserves = %summary.join(", "),
                        "reserves computed",
                    );
                }
            }
            AlmEvent::BlockMonthCompleted { block_id, result } => {
                if self.verbose {
                    tracing::debug!(
                        block_id,
                        month = result.month,
                        account_value = result.total_account_value,
                        policy_count = result.policy_count,
                        "block month completed",
                    );
                }
            }
            AlmEvent::MonthCompleted { month } => {
                tracing::info!(month, "ALM month completed");
            }
            AlmEvent::RunCompleted {
                projection_months,
                elapsed,
            } => {
                tracing::info!(
                    projection_months,
                    elapsed_ms = elapsed.as_secs_f64() * 1000.0,
                    events = self.event_count.load(Ordering::Relaxed),
                    "ALM run completed",
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn event_count_tracks_correctly() {
        let handler = LoggingHandler::new();

        handler.on_event(&AlmEvent::RunStarted {
            projection_months: 12,
            block_count: 1,
            seed_credited_rate: 0.04,
        });
        handler.on_event(&AlmEvent::MonthStarted { month: 0 });
        handler.on_event(&AlmEvent::MonthCompleted { month: 0 });
        handler.on_event(&AlmEvent::RunCompleted {
            projection_months: 12,
            elapsed: Duration::from_millis(50),
        });

        assert_eq!(handler.event_count(), 4);
    }

    #[test]
    fn verbose_handler_counts_block_events() {
        let handler = LoggingHandler::verbose();

        handler.on_event(&AlmEvent::CreditedRateDetermined {
            block_id: "b0".into(),
            month: 0,
            credited_rate: 0.04,
        });
        handler.on_event(&AlmEvent::LiabilitiesStepped {
            block_id: "b0".into(),
            month: 0,
            policies_stepped: 10,
            inforce_count: 10,
        });

        assert_eq!(handler.event_count(), 2);
    }
}
