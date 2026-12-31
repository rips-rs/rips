# Architecture Decision Records

Numbered records of significant architectural decisions: the choice, the
context that drove it, alternatives considered, and consequences. New ADRs
get the next number; superseded ADRs link forward to their replacement
rather than being deleted.

- [001_reserve_recipe_vm20_bridge.md](001_reserve_recipe_vm20_bridge.md) —
  reserve recipe framework bridging product TOML, valuation methods library,
  and basis-specific assumption sets
- [002_actuarial_math_boundary.md](002_actuarial_math_boundary.md) — boundary
  between `actuarial-math` (pure calculations, no DB) and `insurance-core`
  (accounting, ALM, asset modeling, persistence)
- [003_nested_stochastic_scenario_persistence.md](003_nested_stochastic_scenario_persistence.md)
  — nested-stochastic (outer × inner) scenario generation, persistence,
  distribution, and cleanup: emit the conditioning-state *input* (a
  sufficient-statistic snapshot) not the realized output, persist one
  fingerprinted time-zero set for market-audit, regenerate the rest, evict by
  manifest reference-count
- [004_flexible_engine_crate.md](004_flexible_engine_crate.md) — extracting the
  Universal Life cycle engine (58% of `actuarial-math`) into the
  `flexible-engine` crate: one-way dependency, ADR-002 invariants inherited
  unchanged, no facade re-export, and why `assumptions/` travelled with the
  engine rather than staying behind a bridge
- [005_policy_month_driver.md](005_policy_month_driver.md) — one policy-month
  driver in `actuarial-math` owning the clock, premium-due rule, decrement
  order and conventions, with product families (schedule-based, account-based,
  payout) behind a statically-dispatched trait; why not one configurable step
  list for every product; UL stays on its own cycle (issue #226)
