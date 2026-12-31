# Error and Warning Logging System

> **Status:** Substantially implemented for both direction-change
> detection and per-policy diagnostics. Classification, collection,
> tracing bridge, coordinator surfacing, direction-change detection,
> per-policy diagnostic persistence (block-aggregated, with
> NLG-failure and 7702-violation categories), single-run viewers,
> cross-run comparison, magnitude trend across runs, recurring-pattern
> fingerprinting (for both surfaces), and per-category rate-threshold
> monitoring are all live. The only remaining unimplemented piece is
> PostgreSQL mirroring of the ClickHouse copy — see the section at
> the end.

Structured capture of errors, warnings, and informational events across the
Rust engine and Go coordinator, with an opt-in direction-change detector
that flags large month-over-month movements in reserves, account value,
earned rate, and premium cash flow.

## How errors and warnings flow today

```mermaid
flowchart LR
    subgraph Rust["Rust engine (rips-engine)"]
      Code[["projection / ALM /\naccounting bridge code"]]
      DC["DiagnosticCollector\n(Arc<Mutex>, Rayon-safe)"]
      Tracing["tracing macros"]
      PE["ProgressEvent\n(JSON-lines on stdout)"]
      DCD["DirectionChangeDetector\n(opt-in AlmEventHandler)"]
      Code --> Err["InsuranceCoreError /\nProjectionError / ..."]
      Code -->|record| DC
      DC -->|with_tracing()| Tracing
      DC -->|ValidationError\nPolicyError| PE
      DCD -->|record Diagnostic| DC
      DCD -->|DirectionChange| PE
    end
    subgraph Go["Go coordinator (rips-server)"]
      Stdout[[stdout line reader]]
      Stderr[[stderr tail buffer]]
      JobPage["Job detail page"]
      ResultCache["Job ResultCache\n(live direction-change feed)"]
      Metrics["/metrics\n(Prometheus counters)"]
    end
    PE --> Stdout
    Stdout --> JobPage
    Stdout --> ResultCache
    Tracing --> Stderr --> JobPage
    Rust --> Metrics
```

Every diagnostic has one of four severities (`Info`, `Warning`, `Error`,
`Critical`), a category (e.g. `NegativeAccountValue`, `DirectionChange`), a
`Component` tag, and a context block carrying block/policy/month where
known. Anything recorded to a `DiagnosticCollector::with_tracing()` also
fires a structured `tracing` event at the matching level, which gives the
Go coordinator's stderr tail something to show when a run crashes.

## Error and warning classification

| Concept                    | Type (file:line)                                                     |
| -------------------------- | -------------------------------------------------------------------- |
| Top-level core error       | `InsuranceCoreError` (`insurance-core/src/lib.rs:58`)                |
| Database error             | `DatabaseError`, `ClickhouseError` (`insurance-core/src/database/mod.rs`, `insurance-core/src/clickhouse_client.rs`) |
| Accounting bridge error    | `AccountingBridgeError` (`insurance-core/src/projection_accounting_bridge.rs`) |
| Per-run helper error       | `ProjectionError` (`insurance-core/src/projection_helpers.rs`)       |
| ALM / reserve failure      | `DiagnosticCategory::PolicyStepFailed` / `ReserveCalculationFailed` (`insurance-core/src/diagnostics.rs`) |
| Severity level             | `Severity::{Info,Warning,Error,Critical}` (`insurance-core/src/diagnostics.rs:18`) |
| Component label            | `Component` (`insurance-core/src/diagnostics.rs:42`)                 |
| Diagnostic category        | `DiagnosticCategory` (`insurance-core/src/diagnostics.rs:73`)        |
| Direction-change variant   | `DirectionChange` (`insurance-core/src/alm/direction_change.rs`)     |

### Categories in use

`DiagnosticCategory` is the primary discriminator in the collector. Current
variants:

- **Projection engine** — `AssumptionOutOfRange`, `UnexpectedCalculationResult`, `NegativeAccountValue`, `ProjectionTruncated`, `UnmappedCashFlowCategory`
- **ALM orchestrator** — `MissingInnerLoopConfig`, `MissingProductKey`, `PolicyStepFailed`, `ReserveCalculationFailed`, `CreditedRateStrategyMissing`, `AssetModelMissing`, `AssumptionsMissing`, `ValidationFailed`
- **Direction detection** — `DirectionChange`

When an authoring site needs a new category, add it to the enum plus the
`Display` arm in `diagnostics.rs` and add a convenience method on
`DiagnosticCollector`; the existing call sites are good templates.

### Severity → tracing level mapping

`DiagnosticCollector::emit_tracing_event` (`diagnostics.rs:346`) maps:

- `Info` → `tracing::info!`
- `Warning` → `tracing::warn!`
- `Error`, `Critical` → `tracing::error!` (with a `severity` field on the
  record so the two can be distinguished downstream)

## Diagnostic collection

The central type is `DiagnosticCollector` (`insurance-core/src/diagnostics.rs:301`).
Key properties:

- **Rayon-safe**: clones share the same backing `Arc<Mutex<Vec<Diagnostic>>>`,
  so handing a collector to every Rayon worker and to every sub-routine is
  zero-ceremony.
- **Opt-in tracing mirror**: `DiagnosticCollector::with_tracing()` emits a
  structured `tracing` event for every recorded diagnostic in real time. Use
  for long-running jobs where you want live visibility; skip it for
  microbenchmarks where you just want the totals.
- **Convenience constructors** for `DiagnosticContext` — `::alm`,
  `::alm_policy`, `::alm_reserves`, `::projection` — so call sites don't
  hand-build the struct literal.
- **Convenience recorders** on the collector itself — `alm_missing_product_key`,
  `alm_reserve_failed`, `warn_negative_account_value`, etc. — one per common
  failure mode. The method body is the canonical record for that category.

### Run summary

`DiagnosticCollector::summary()` returns a `DiagnosticSummary` with counts
by severity and by category. Tests and the end-of-run output path use this
to decide whether a run "succeeded with warnings" vs. "succeeded cleanly".

## Surface to the coordinator

The Rust engine is a subprocess of the Go `rips-server`. Three channels
carry error information between them:

1. **JSON-lines on stdout** — structured events, parsed by
   `rips-server/internal/engine/progress.go`. Variants currently surfaced
   this way: `validation_error`, `policy_error`, `run_failed`,
   `direction_change`, plus the non-error progress events.
2. **Plain stderr** — `tracing` output. `rips-server/internal/engine/runner.go`
   keeps the last 8KB in a tail buffer and splices it into the job failure
   message as a last-resort fallback (stack traces, panics, anything the
   engine couldn't report structurally before dying).
3. **Prometheus `/metrics`** — the standalone `rips-worker` binary exposes
   counters for batches, GPU usage, and failed batches. Intended for
   long-running worker fleets, not per-job use.

### Job-page error surfacing

On `/jobs/{id}`, a failed run renders in a priority ladder:

1. `run_failed.error` from the structured event
2. The most recent `validation_error.message` captured in
   `RunResult.LastValidationError`
3. The trimmed stderr tail
4. The generic fallback `"engine exited with error"`

This is documented in more detail in `rips-server/AGENTS.md` under "Error
Surfacing".

## Direction change detection

`DirectionChangeDetector` (`insurance-core/src/alm/direction_change.rs`)
is an opt-in `AlmEventHandler` that watches block-level signals for
step changes between consecutive observations. Enabled via
`RunConfig.direction_change_detection`:

```json
{
  "direction_change_detection": {
    "enabled": true,
    "thresholds": {
      "reserve_change": 0.20,
      "premium_variance": 0.15,
      "account_value_drop": 0.50,
      "earned_rate_swing": 0.25
    }
  }
}
```

Any omitted threshold falls back to its default (matching the numbers
above). The block is entirely omitted by default so unrelated runs pay
zero overhead.

### What it watches

| `AlmEvent`                             | Signal                                 | Default threshold |
| -------------------------------------- | -------------------------------------- | ----------------- |
| `ReservesComputed { reserves }`        | Relative change per reserve basis      | 20%               |
| `BlockMonthCompleted { result }`       | Relative drop in `total_account_value` | 50% drop only     |
| `BlockMonthCompleted { result }`       | Relative change in `earned_rate`       | 25%               |
| `BlockMonthCompleted { result }`       | Relative change in `cash_flows.premiums_received` | 15%    |

The detector keeps a rolling **per-block single-observation baseline**.
Month 0 seeds that baseline without emitting — you need two observations
before "change" is meaningful. The account-value signal only flags drops
(growth is not a surprise worth paging on).

### Emission

Every detected change produces:

1. A `Diagnostic` with severity `Warning` and category `DirectionChange`
   recorded on the detector's `DiagnosticCollector`. When the collector
   was built with `with_tracing()` (the wiring in `rips-engine` does this),
   a `tracing::warn!` event fires as well.
2. A `ProgressEvent::DirectionChange` on stdout, carrying a kind
   (`"reserve_jump"` / `"av_collapse"` / `"earned_rate_swing"` /
   `"premium_shift"` / `"assumption_fallback"`), block id, month, the
   relative percentage change, and a short human-readable detail.

The Go coordinator parses `direction_change` in `progress.go`, appends
it to the job's in-memory `ResultCache.dirChanges`, and fans it out to
SSE subscribers. The in-memory cache is evicted when the job enters a
terminal state — it is the *live-feed* layer only. Persistent copies
live in ClickHouse (see "ClickHouse persistence" below).

### ClickHouse persistence

Direction changes are persisted to ClickHouse as part of the run's
post-completion writes (`src/bin/rips-engine/projection.rs` calls
`insert_direction_changes(&dc_rows)`). The insert is non-fatal — a
ClickHouse outage warns but does not fail the run; the live SSE feed
still reaches subscribers.

The schema (`ClickhouseDirectionChange` in `insurance-core/src/clickhouse_client.rs`):

| Column | Type | Notes |
|--------|------|-------|
| `run_id` | UUID | Joins to the run's other ClickHouse rows |
| `block_id` | String | Natural key part 1 |
| `month` | u32 | Natural key part 2 |
| `kind` | String | Natural key part 3 (`reserve_jump`, `av_collapse`, etc.) |
| `detail` | String | Human-readable summary |
| `percentage_change` | f64 | The relative change that tripped the threshold |
| `prev_value`, `new_value` | Option<f64> | Populated for non-reserve kinds |
| `category` | Option<String> | Reserve `basis_name` for `reserve_jump` |
| `extras` | String | JSON for `assumption_fallback` future use |

`(run_id, block_id, month, kind)` is the deterministic-join key for
cross-run comparison.

### Single-run viewer

`GET /runs/{id}/direction-changes` (Go handler `runDirectionChanges`,
template `run_direction_changes.html`) reads from ClickHouse via
`FetchDirectionChanges`. Renders a table grouped by kind with kind-
counts. States: unavailable (CH down), error (query failed), empty,
present.

### Cross-run comparison

`GET /runs/{id}/direction-changes/compare?other={id}` (Go handler
`runDirectionChangesCompare`, template `run_direction_changes_compare.html`)
diffs two runs' direction-change sets. The diff (`DiffDirectionChanges`
in `internal/ledger/direction_change_diff.go`) groups events into:

- `OnlyInA` — present in run A, absent in run B
- `OnlyInB` — present in run B, absent in run A
- `Shifted` — same `(block_id, month, kind)` but with a different
  `percentage_change` between runs

This is the variance-analysis primitive — "what changed about run B's
direction changes vs. the baseline run A."

### Magnitude trend across recent runs

`GET /runs/{id}/direction-changes/trend?block=...&month=...&kind=...`
(handler `runDirectionChangesTrend`, template
`run_direction_changes_trend.html`) plots the `percentage_change`
history for a single `(block_id, month, kind)` across up to the last
50 runs as an inline SVG sparkline. The current run's data point is
highlighted so the auditor can see whether the magnitude is an
outlier or a recurring pattern, drifting or oscillating. Reached
from each row of `/runs/{id}/direction-changes` via a "history >"
link.

### Recurring-pattern fingerprinting

`GET /runs/{id}/direction-changes/patterns` (handler
`runDirectionChangesPatterns`, template
`run_direction_changes_patterns.html`) is the variance-analysis
shortcut for "is this run breaking something new, or is it the same
chronic issue we keep hitting?" For every direction-change event in
the current run, it shows how many of the last 20 terminal runs
(status = `completed` or `failed`) also tripped the same natural
key, plus the magnitude min/max/median across those occurrences.

Two ClickHouse queries:

1. `FetchDirectionChanges(currentRunID)` for this run's events
2. `FetchDirectionChangePatterns(runLimit=20)` — single GROUP BY on
   `(block_id, month, kind)` joined against the most-recent N rows
   of `projection_runs_metadata`, returning per-key
   count/min/max/median (median via ClickHouse's native
   `quantile(0.5)`).

Joined in Go (`joinDirectionChangePatterns`) with three highlight
tiers: **new** (occurrence_count = 1, only this run), **chronic**
(occurrence_count ≥ ceil(runLimit / 2), at least half), and the
neutral middle (rendered as a plain `N/M` count).

## Per-policy diagnostics persistence

Per-policy diagnostics (`NegativeAccountValue`,
`ReserveCalculationFailed`, `PolicyStepFailed`,
`UnexpectedCalculationResult`, `AssumptionOutOfRange`,
`ProjectionTruncated`) ride a parallel persistence + viewer surface
on the `block_diagnostic_counts` ClickHouse table (migration 04).

**Aggregation grain.** Per-policy diagnostics fire at
`(policy_id, month)` granularity, which is too high-cardinality for
cross-run pattern fingerprinting — the exact `policy_id × month`
pair is mostly unique per run, so the same natural key wouldn't
recur. Before persisting, the engine rolls them up to
`(block_id, month, category)` via
`ClickhouseBlockDiagnosticCount::aggregate` (which also picks the
highest severity in the group and keeps up to 5 sample policy_ids
for in-run drill-down). This keeps the row count bounded
(~10 × 600 × 5 ≈ 30K worst case) and the natural key coarse enough
to recur across runs — same shape that makes direction-change
fingerprinting work.

**Categories that ride other surfaces.** `DirectionChange` is
filtered out (rides its own dedicated `direction_changes` table);
`ValidationFailed` / `MissingProductKey` / `MissingInnerLoopConfig`
are run-/startup-level and don't fit the `(block, month, category)`
key.

**Single-run viewer.** `GET /runs/{id}/diagnostics` (handler
`runDiagnostics`, template `run_diagnostics.html`) reads from
`block_diagnostic_counts` for the run and renders one row per
aggregated tuple with category badges and severity counts.

**Cross-run patterns viewer.** `GET /runs/{id}/diagnostics/patterns`
(handler `runDiagnosticsPatterns`, template
`run_diagnostics_patterns.html`) shows for every aggregated row in
the current run how many of the last 20 terminal runs hit the same
key, plus per-run count statistics (median / max / sum). Same
**new** / **chronic** / `N/M` badge tiering as the direction-change
patterns viewer.

### Per-category rate-threshold monitoring

Optional `error_thresholds` block on `RunConfig`
(`ErrorThresholdsConfig` in `src/engine.rs`) configures per-category
maximum tolerated rates expressed as a fraction of
`total_policies × projection_months`. Each persistable diagnostic
category has its own optional threshold:

```json
{
  "error_thresholds": {
    "negative_account_value": 0.05,
    "nlg_failure": 0.10,
    "tax_7702_violation": 0.01,
    "policy_step_failed": 0.001
  }
}
```

At run completion, `compute_threshold_breaches` in
`src/bin/rips-engine/projection.rs` counts diagnostics per category,
compares against the configured threshold (strict greater-than), and
for each breach:

1. Records a `Critical`-severity `ThresholdExceeded` diagnostic onto
   the run's collector (so it shows up in the in-memory diagnostics
   summary and any future tracing pipeline).
2. Writes a `ThresholdBreach` entry to `RunManifest.threshold_breaches`
   carrying `(category, count, policy_months, rate, threshold)`.

The Go server (`runDiagnostics` handler in
`internal/web/pages.go`) reads the breach list from the catalog's
loaded run snapshot and renders a red banner at the top of
`/runs/{id}/diagnostics` listing each breached category with its
observed rate vs the configured threshold.

Soft surface only — the run does not fail. A future `--strict-thresholds`
flag could promote breach to a non-zero exit code if needed.

### Future reserved variant

`DirectionChange::AssumptionFallbackTriggered { original, fallback, reason,
… }` is reserved for a future integration where an assumption resolver
reports fallbacks (e.g. defaulted mortality table, scenario curve falling
back to a baseline). The detector itself does not fire this variant today;
call sites that know about fallbacks can record it on the same collector
via the detector's emitter without needing any further hookup.

## Not implemented yet

A few pieces from the original design proposal remain unbuilt:

- **PostgreSQL mirror of the ClickHouse `direction_changes` and
  `block_diagnostic_counts` tables.** Today both surfaces only live
  in ClickHouse; if ClickHouse is down, the single-run / patterns /
  trend / comparison pages all render "unavailable". The ledger-
  aggregation flow already mirrors data from ClickHouse to
  PostgreSQL — these tables could ride the same path. *Rationale
  for deferral:* ClickHouse uptime has not been a problem in
  practice; PG mirroring is duplication work without a clear forcing
  function.
- ~~`ErrorMonitor` with rate thresholds~~ **Done.** Per-category
  rate-threshold monitoring is live via `ErrorThresholdsConfig` on
  `RunConfig`. Each persistable diagnostic category can specify a
  maximum tolerated fraction of `total_policies × projection_months`;
  exceeding it at run completion records a `Critical`-severity
  `ThresholdExceeded` diagnostic and writes a `ThresholdBreach` entry
  on the run manifest. The Go server reads the manifest's breach
  list and renders a red banner at the top of
  `/runs/{id}/diagnostics`. Soft surface only — the run does not
  fail. The compute pass lives in
  `src/bin/rips-engine/projection.rs::compute_threshold_breaches`
  and is gated behind the optional `error_thresholds` config block.
- ~~NLG-failure and 7702-violation diagnostic categories.~~ **Done.**
  `DiagnosticCategory::NlgFailure` and `DiagnosticCategory::Tax7702Violation`
  ride the persistence path. Recorded by the ALM orchestrator
  (`record_per_policy_diagnostics` in `insurance-core/src/alm/mod.rs`)
  after each `step_one_policy` call, gated on
  `entry.state.nlg_ever_failed` and `period.tax_7702_qualifies`
  respectively. Visible on `/runs/{id}/diagnostics` and the
  patterns viewer.
- **Per-policy granularity history** — the patterns viewer is
  intentionally block-aggregated. If a future workflow needs "has
  policy P hit NegAV in any of the last 20 runs?" the answer would
  be a parallel per-policy-grain ClickHouse table. Not built today
  because the cardinality math doesn't favour cross-run
  fingerprinting at the policy level (the exact `policy_id × month`
  pair is mostly unique per run, so the same key wouldn't recur).
