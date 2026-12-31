//! Event system for ALM orchestrator observability and extensibility.
//!
//! Provides a synchronous observer pattern that lets external code observe
//! every phase boundary in the ALM monthly loop. Zero overhead when no
//! handlers are registered.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::types::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};

/// Events emitted at phase boundaries during an ALM run.
///
/// All variants carry owned data (no lifetimes) so handlers can store
/// events freely. Payload types that wrap collections are cloned at
/// the emit site — this is intentional for observability correctness.
#[derive(Debug, Clone)]
pub enum AlmEvent {
    /// Emitted after input validation completes successfully.
    ValidationCompleted {
        total_inforce: usize,
        active_product_keys: usize,
        warnings: usize,
    },
    /// Emitted once at the start of `run_with_diagnostics`.
    RunStarted {
        projection_months: u32,
        block_count: usize,
        seed_credited_rate: f64,
    },
    /// Emitted before the block loop each month.
    MonthStarted { month: u32 },
    /// Phase 1: Credited rate determined for a block.
    CreditedRateDetermined {
        block_id: String,
        month: u32,
        credited_rate: f64,
    },
    /// Phase 2: Liabilities stepped for a block.
    LiabilitiesStepped {
        block_id: String,
        month: u32,
        policies_stepped: usize,
        inforce_count: usize,
    },
    /// Phase 3: Cash flows processed for a block.
    CashFlowsProcessed {
        block_id: String,
        month: u32,
        cash_flows: BlockCashFlows,
    },
    /// Phase 4: Month-end valuation completed for a block.
    ///
    /// Boxed to keep `AlmEvent` compact across all variants.
    ValuationCompleted {
        block_id: String,
        month: u32,
        portfolio: Box<AssetPortfolio>,
    },
    /// Phase 5: Reserves computed for a block (only when non-empty).
    ReservesComputed {
        block_id: String,
        month: u32,
        reserves: HashMap<String, f64>,
    },
    /// Phase 6: Block-month processing completed.
    ///
    /// The result is boxed: it is by far the largest variant, and the event is
    /// emitted by value once per block-month, so the box replaces a ~490-byte
    /// copy on every emission with one small allocation.
    BlockMonthCompleted {
        block_id: String,
        result: Box<MonthlyBlockResult>,
    },
    /// Emitted after the block loop each month.
    MonthCompleted { month: u32 },
    /// Emitted once at the end of `run_with_diagnostics`.
    RunCompleted {
        projection_months: u32,
        elapsed: Duration,
    },
}

/// Discriminant for [`AlmEvent`] variants so handlers can declare interest
/// without requiring the orchestrator to eagerly clone unselected payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlmEventKind {
    ValidationCompleted,
    RunStarted,
    MonthStarted,
    CreditedRateDetermined,
    LiabilitiesStepped,
    CashFlowsProcessed,
    ValuationCompleted,
    ReservesComputed,
    BlockMonthCompleted,
    MonthCompleted,
    RunCompleted,
}

impl AlmEventKind {
    /// All event kinds in declaration order.
    pub const ALL: [Self; 11] = [
        Self::ValidationCompleted,
        Self::RunStarted,
        Self::MonthStarted,
        Self::CreditedRateDetermined,
        Self::LiabilitiesStepped,
        Self::CashFlowsProcessed,
        Self::ValuationCompleted,
        Self::ReservesComputed,
        Self::BlockMonthCompleted,
        Self::MonthCompleted,
        Self::RunCompleted,
    ];

    #[inline]
    const fn bit(self) -> u16 {
        1u16 << (self as u16)
    }
}

impl AlmEvent {
    /// Return the [`AlmEventKind`] discriminant for this event.
    #[inline]
    pub const fn kind(&self) -> AlmEventKind {
        match self {
            Self::ValidationCompleted { .. } => AlmEventKind::ValidationCompleted,
            Self::RunStarted { .. } => AlmEventKind::RunStarted,
            Self::MonthStarted { .. } => AlmEventKind::MonthStarted,
            Self::CreditedRateDetermined { .. } => AlmEventKind::CreditedRateDetermined,
            Self::LiabilitiesStepped { .. } => AlmEventKind::LiabilitiesStepped,
            Self::CashFlowsProcessed { .. } => AlmEventKind::CashFlowsProcessed,
            Self::ValuationCompleted { .. } => AlmEventKind::ValuationCompleted,
            Self::ReservesComputed { .. } => AlmEventKind::ReservesComputed,
            Self::BlockMonthCompleted { .. } => AlmEventKind::BlockMonthCompleted,
            Self::MonthCompleted { .. } => AlmEventKind::MonthCompleted,
            Self::RunCompleted { .. } => AlmEventKind::RunCompleted,
        }
    }
}

/// Trait for handling ALM events.
///
/// `Send + Sync` is required because block-level events fire from Rayon
/// worker threads. Stateful handlers should use interior mutability
/// (`Mutex`, `Atomic*`).
///
/// Handlers match on variants they care about and ignore the rest with `_ => {}`.
pub trait AlmEventHandler: Send + Sync {
    /// Returns `true` if this handler inspects events of `kind`.
    ///
    /// Defaults to `true` for backward compatibility. Concrete handlers that
    /// only inspect a subset of variants should narrow this so the orchestrator
    /// skips cloning expensive payloads (e.g. `ValuationCompleted`,
    /// `CashFlowsProcessed`, `ReservesComputed`) when no registered handler
    /// wants them.
    fn wants(&self, _kind: AlmEventKind) -> bool {
        true
    }

    /// Called for each event emitted during an ALM run.
    fn on_event(&self, event: &AlmEvent);
}

/// Dispatches ALM events to registered handlers.
///
/// Immutable after construction — no `Mutex` on the dispatch hot path.
/// `Clone` is cheap (Arc clone) for passing into Rayon closures.
/// When no handlers are registered (or none want a given [`AlmEventKind`]),
/// `wants(kind)` and `emit()` short-circuit in $O(1)$ bitmask time.
#[derive(Clone)]
pub struct AlmEventDispatcher {
    handlers: Arc<Vec<Arc<dyn AlmEventHandler>>>,
    wanted_mask: u16,
}

impl AlmEventDispatcher {
    /// Create a dispatcher with the given handlers.
    pub fn new(handlers: Vec<Arc<dyn AlmEventHandler>>) -> Self {
        let mut wanted_mask = 0u16;
        for handler in &handlers {
            for kind in AlmEventKind::ALL {
                if handler.wants(kind) {
                    wanted_mask |= kind.bit();
                }
            }
        }
        Self {
            handlers: Arc::new(handlers),
            wanted_mask,
        }
    }

    /// Returns true if no handlers are registered.
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    /// Returns true if at least one registered handler wants `kind`.
    #[inline]
    pub const fn wants(&self, kind: AlmEventKind) -> bool {
        (self.wanted_mask & kind.bit()) != 0
    }

    /// Returns a clone of the handler list (used for appending).
    pub fn handlers_vec(&self) -> Vec<Arc<dyn AlmEventHandler>> {
        self.handlers.as_ref().clone()
    }

    /// Emit an event to all registered handlers that want its [`AlmEventKind`].
    ///
    /// Returns immediately if no registered handler wants the event kind.
    #[inline]
    pub fn emit(&self, event: &AlmEvent) {
        let kind = event.kind();
        if !self.wants(kind) {
            return;
        }
        for handler in self.handlers.iter() {
            if handler.wants(kind) {
                handler.on_event(event);
            }
        }
    }
}

impl Default for AlmEventDispatcher {
    fn default() -> Self {
        Self {
            handlers: Arc::new(Vec::new()),
            wanted_mask: 0,
        }
    }
}

impl std::fmt::Debug for AlmEventDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlmEventDispatcher")
            .field("handler_count", &self.handlers.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Test handler that counts events and optionally records them.
    struct TestHandler {
        event_count: AtomicUsize,
        events: Mutex<Vec<String>>,
    }

    impl TestHandler {
        fn new() -> Self {
            Self {
                event_count: AtomicUsize::new(0),
                events: Mutex::new(Vec::new()),
            }
        }

        fn count(&self) -> usize {
            self.event_count.load(Ordering::SeqCst)
        }

        fn event_names(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    impl AlmEventHandler for TestHandler {
        fn on_event(&self, event: &AlmEvent) {
            self.event_count.fetch_add(1, Ordering::SeqCst);
            let name = match event {
                AlmEvent::ValidationCompleted { .. } => "ValidationCompleted",
                AlmEvent::RunStarted { .. } => "RunStarted",
                AlmEvent::MonthStarted { .. } => "MonthStarted",
                AlmEvent::CreditedRateDetermined { .. } => "CreditedRateDetermined",
                AlmEvent::LiabilitiesStepped { .. } => "LiabilitiesStepped",
                AlmEvent::CashFlowsProcessed { .. } => "CashFlowsProcessed",
                AlmEvent::ValuationCompleted { .. } => "ValuationCompleted",
                AlmEvent::ReservesComputed { .. } => "ReservesComputed",
                AlmEvent::BlockMonthCompleted { .. } => "BlockMonthCompleted",
                AlmEvent::MonthCompleted { .. } => "MonthCompleted",
                AlmEvent::RunCompleted { .. } => "RunCompleted",
            };
            self.events.lock().unwrap().push(name.to_string());
        }
    }

    #[test]
    fn empty_dispatcher_is_noop() {
        let dispatcher = AlmEventDispatcher::default();
        assert!(dispatcher.is_empty());
        // Should not panic
        dispatcher.emit(&AlmEvent::RunStarted {
            projection_months: 12,
            block_count: 1,
            seed_credited_rate: 0.04,
        });
    }

    #[test]
    fn handler_receives_events() {
        let handler = Arc::new(TestHandler::new());
        let dispatcher = AlmEventDispatcher::new(vec![handler.clone()]);
        assert!(!dispatcher.is_empty());

        dispatcher.emit(&AlmEvent::RunStarted {
            projection_months: 12,
            block_count: 2,
            seed_credited_rate: 0.04,
        });
        dispatcher.emit(&AlmEvent::MonthStarted { month: 0 });
        dispatcher.emit(&AlmEvent::MonthCompleted { month: 0 });
        dispatcher.emit(&AlmEvent::RunCompleted {
            projection_months: 12,
            elapsed: Duration::from_millis(100),
        });

        assert_eq!(handler.count(), 4);
        assert_eq!(
            handler.event_names(),
            vec![
                "RunStarted",
                "MonthStarted",
                "MonthCompleted",
                "RunCompleted"
            ]
        );
    }

    #[test]
    fn multiple_handlers_all_receive_events() {
        let h1 = Arc::new(TestHandler::new());
        let h2 = Arc::new(TestHandler::new());
        let dispatcher = AlmEventDispatcher::new(vec![h1.clone(), h2.clone()]);

        dispatcher.emit(&AlmEvent::MonthStarted { month: 0 });
        dispatcher.emit(&AlmEvent::MonthCompleted { month: 0 });

        assert_eq!(h1.count(), 2);
        assert_eq!(h2.count(), 2);
    }

    #[test]
    fn dispatcher_clone_shares_handlers() {
        let handler = Arc::new(TestHandler::new());
        let dispatcher = AlmEventDispatcher::new(vec![handler.clone()]);
        let cloned = dispatcher.clone();

        dispatcher.emit(&AlmEvent::MonthStarted { month: 0 });
        cloned.emit(&AlmEvent::MonthCompleted { month: 0 });

        // Both emit to the same handler
        assert_eq!(handler.count(), 2);
    }

    #[test]
    fn thread_safety_under_rayon() {
        use rayon::prelude::*;

        let handler = Arc::new(TestHandler::new());
        let dispatcher = AlmEventDispatcher::new(vec![handler.clone()]);

        let block_ids: Vec<String> = (0..10).map(|i| format!("block_{}", i)).collect();

        block_ids.par_iter().for_each(|block_id| {
            dispatcher.emit(&AlmEvent::CreditedRateDetermined {
                block_id: block_id.clone(),
                month: 0,
                credited_rate: 0.04,
            });
        });

        assert_eq!(handler.count(), 10);
    }

    #[test]
    fn event_ordering_single_block_month() {
        let handler = Arc::new(TestHandler::new());
        let dispatcher = AlmEventDispatcher::new(vec![handler.clone()]);

        // Simulate one block-month
        dispatcher.emit(&AlmEvent::CreditedRateDetermined {
            block_id: "b0".into(),
            month: 0,
            credited_rate: 0.04,
        });
        dispatcher.emit(&AlmEvent::LiabilitiesStepped {
            block_id: "b0".into(),
            month: 0,
            policies_stepped: 5,
            inforce_count: 5,
        });
        dispatcher.emit(&AlmEvent::CashFlowsProcessed {
            block_id: "b0".into(),
            month: 0,
            cash_flows: BlockCashFlows::default(),
        });
        dispatcher.emit(&AlmEvent::ValuationCompleted {
            block_id: "b0".into(),
            month: 0,
            portfolio: Box::new(AssetPortfolio::new(1000.0)),
        });
        dispatcher.emit(&AlmEvent::BlockMonthCompleted {
            block_id: "b0".into(),
            result: Box::new(MonthlyBlockResult {
                reserve_movements: Default::default(),
                month: 0,
                credited_rate: 0.04,
                earned_rate: 0.04,
                cash_flows: BlockCashFlows::default(),
                by_product: Default::default(),
                ending_asset_portfolio: AssetPortfolio::new(1000.0),
                total_account_value: 1000.0,
                total_reserves: HashMap::new(),
                total_policy_loans: 0.0,
                policy_count: 5,
                total_eom_inforce: 5.0,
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
        });

        assert_eq!(
            handler.event_names(),
            vec![
                "CreditedRateDetermined",
                "LiabilitiesStepped",
                "CashFlowsProcessed",
                "ValuationCompleted",
                "BlockMonthCompleted",
            ]
        );
    }

    struct NarrowHandler {
        seen: AtomicUsize,
    }

    impl AlmEventHandler for NarrowHandler {
        fn wants(&self, kind: AlmEventKind) -> bool {
            matches!(
                kind,
                AlmEventKind::RunStarted | AlmEventKind::BlockMonthCompleted
            )
        }

        fn on_event(&self, _event: &AlmEvent) {
            self.seen.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn wants_short_circuits_unwanted_event_kinds() {
        let empty = AlmEventDispatcher::default();
        for kind in AlmEventKind::ALL {
            assert!(!empty.wants(kind));
        }

        let narrow = Arc::new(NarrowHandler {
            seen: AtomicUsize::new(0),
        });
        let dispatcher = AlmEventDispatcher::new(vec![narrow.clone()]);

        assert!(dispatcher.wants(AlmEventKind::RunStarted));
        assert!(dispatcher.wants(AlmEventKind::BlockMonthCompleted));
        assert!(!dispatcher.wants(AlmEventKind::ValuationCompleted));
        assert!(!dispatcher.wants(AlmEventKind::CashFlowsProcessed));
        assert!(!dispatcher.wants(AlmEventKind::ReservesComputed));

        dispatcher.emit(&AlmEvent::RunStarted {
            projection_months: 12,
            block_count: 1,
            seed_credited_rate: 0.04,
        });
        dispatcher.emit(&AlmEvent::ValuationCompleted {
            block_id: "b0".into(),
            month: 1,
            portfolio: Box::new(AssetPortfolio::new(100.0)),
        });
        dispatcher.emit(&AlmEvent::CashFlowsProcessed {
            block_id: "b0".into(),
            month: 1,
            cash_flows: BlockCashFlows::default(),
        });

        assert_eq!(narrow.seen.load(Ordering::SeqCst), 1);
    }
}
