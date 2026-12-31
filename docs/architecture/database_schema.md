# Database Schema Documentation

RIPS uses a two-database architecture:

- **PostgreSQL (`rips`)** — Permanent "Books of Record" (chart of accounts, blocks,
  policies, run metadata, aggregated ledger entries) plus Go server coordination
  and inforce load tables.
- **ClickHouse (`projections`)** — High-volume "Working Ledger" and tracestore
  (per-run double-entry transactions, policy monthly periods, calculation traces,
  block-level ALM/reserve summaries, diagnostics, and GOES SERT scenarios).

For the authoritative migration files and ownership rules, see
[`migrations/README.md`](../../migrations/README.md).

## Core Principles

- **Accounting-Centric:** Every financial event is recorded as an immutable,
  double-entry transaction (debits = credits).
- **Eight-Digit Accounts (`AA-BB-CC-DD`):** Accounts carry no basis letter; per-basis
  presentation lives in `config/product_mappings.toml` (`[[presentation]]`). See
  [chart_of_accounts.md](chart_of_accounts.md).
- **UUID Primary Keys:** Core domain entities use `UUID` keys for distributed
  compatibility; high-volume child rows (`journal_entries`) use `BIGSERIAL`.
- **Strict PostgreSQL Migration Ownership:** Go server/inforce tables are owned
  exclusively by `rips-server/internal/database/migrations/`; core accounting
  tables are owned by `migrations/*.sql`.

---

## PostgreSQL (`rips`)

### 1. Core Accounting & Ledger Tables (`migrations/*.sql`)

| Table | Purpose | Key Columns & Constraints |
|---|---|---|
| `chart_of_accounts` | Master chart of accounts (`AA-BB-CC-DD` plus legacy letter codes retained for historical postings) | `id UUID PK`, `account_code VARCHAR(20) UNIQUE NOT NULL`, `account_type VARCHAR(20)` (`Asset`/`Liability`/`Equity`/`Revenue`/`Expense` via `chart_of_accounts_account_type_chk`), `is_active BOOLEAN` |
| `blocks` | Business block definitions (ALM block grouping) | `id UUID PK`, `block_code VARCHAR UNIQUE`, `name`, `description` |
| `default_account_mappings` | Default category → `account_code` mapping table (recoded to 8-digit codes in `20260914000010`) | `category`, `account_code` (`FK → chart_of_accounts(account_code)`) |
| `projection_runs` | Projection run metadata & parameters | `id UUID PK`, `run_started_at`, `run_completed_at`, `status`, `projection_parameters JSONB`, `run_name`, `owner_id`, `description`, `projection_start_date DATE` |
| `policies` | Base policy records with actuarial attributes (`20260304000002`) | `id UUID PK`, `policy_number VARCHAR(50) UNIQUE`, `product_type`, `issue_date`, `status`, actuarial fields (`issue_age`, `face_amount`, `gender`, `risk_class`, etc.) |
| `transactions` | Double-entry transaction headers (policy-scoped, block-scoped, or `ledger-aggregation` rollups) | `id UUID PK`, `projection_run_id FK → projection_runs(id)`, `policy_id UUID NULL FK → policies(id)`, `block_id UUID NULL FK → blocks(id)`, `projection_date DATE`, `transaction_date TIMESTAMPTZ`, `source`, `transactions_scope_chk` (`policy_id IS NOT NULL OR block_id IS NOT NULL OR source = 'ledger-aggregation'`) |
| `journal_entries` | Immutable debit/credit lines per transaction | `id BIGSERIAL PK`, `transaction_id FK → transactions(id)`, `account_id FK → chart_of_accounts(id)`, `debit DECIMAL(18,4)`, `credit DECIMAL(18,4)`, `debit_or_credit_required`, `debit_and_credit_exclusive` |
| `mortality_tables` / assumption tables | Reference mortality/assumption tables (`20260304000000`) | Seeded mortality and assumption metadata |

### 2. Go Server & Inforce Tables (`rips-server/internal/database/migrations/001..016`)

Applied automatically on `rips-server` startup via its embedded migration runner
(`schema_migrations` + PostgreSQL advisory lock):

| Table | Purpose | Key Columns & Constraints |
|---|---|---|
| `jobs` | Projection job queue, lifecycle status, config JSON, manifest, and result preservation | `id UUID PK`, `parent_job_id`, `status` (`jobs_status_chk`), `total_transactions BIGINT`, `aggregation_status`, `preserve_results BOOLEAN` |
| `workers` | Registered Go/Rust worker nodes, health heartbeats, GPU info, and engine build provenance | `id`, `gpu_info JSONB`, `engine_build JSONB` |
| `run_sets` | Named groupings of related projection runs (e.g., comparison / sensitivity sets) | `id UUID PK`, run-set metadata & member links |
| `inforce_loads` | Versioned CSV/inforce ingestion batches | `id UUID PK`, load metadata & checksums |
| `inforce_policies` | Per-load policy inforce rows (`TERM`, `WL`, `UL`, `IUL`, `GUL`, `VUL`, `SUL`, `VA`, `FA`, `ISWL`, `PAR_WL`, `RILA` via `inforce_policies_product_type_chk`) | `PK (load_id, policy_id)`, `audit_flag`, `death_benefit_option`, `minimum_monthly_premium`, loan terms |
| `inforce_va` | Variable/fixed/index annuity rider and separate-account inforce fields (`006`, `015`) | Rider elections (GMDB, GLWB, GMAB, GMMB, GMIB), benefit bases, allocations |
| `inforce_fund_buckets` | Bucketed fund balances (IUL index segments / VUL buckets) | Per-policy bucket allocations and balances |
| `inforce_ul` | Legacy UL inforce extension table (`006`) | Retained for backwards compatibility; currently unused by the Rust engine |

---

## ClickHouse (`projections`)

Authoritative DDL lives in `migrations/clickhouse/01_initial_schema.sql` through
`42_projection_results_summary_ttl.sql`, applied via
`./migrations/clickhouse/run_migrations.sh`. All run-scoped tables are
partitioned by `projection_run_id` (single key) so `rips-prune` can drop expired
runs cleanly, and carry automatic TTLs (`26`, `37`, `42`). See
[`docs/operations/clickhouse_queries.md`](../operations/clickhouse_queries.md)
for query recipes and the full column/MV reference.

| Family | Tables / Materialized Views | Purpose |
|---|---|---|
| **Working ledger & rollups** | `projection_runs_metadata`, `projection_transactions`, `projection_results_summary`, `v_run_account_monthly`, `v_run_subaccount_monthly` | Denormalized double-entry journal lines (`emitter`, `sub_account`), per-account and per-sub-account monthly rollups, and `SummingMergeTree` summaries |
| **Policy audit & trace** | `policy_snapshots`, `policy_monthly_period`, `policy_reserve_breakdown`, `policy_calculation_trace` | Per-policy monthly cash flows, charges, expenses, commissions, rider flows, reserve components, and full calculation trace DAGs |
| **Block ALM & reserves** | `block_asset_monthly`, `block_liability_monthly`, `v_block_liability_monthly` (MV), `block_reserve_monthly`, `block_scenario_reserve` | Monthly asset MV/BV/earned-rate series, block liability aggregates, reserve movements (`model_tier`, `struck`), and stochastic scenario reserve distributions |
| **Diagnostics & errors** | `direction_changes`, `block_diagnostic_counts`, `run_errors`, `system_errors` | Direction-change alerts, per-block diagnostic tallies, and structured engine/server error logs |
| **Reference scenarios** | `goes_sert_scenarios` | Procured NAIC GOES SERT scenario curves |
