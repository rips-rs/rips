# Database Migrations Inventory

RIPS has three migration locations, each with a distinct role:

| Location | Target DB | Runner | Status |
|---|---|---|---|
| `rips-server/internal/database/migrations/` | PostgreSQL (jobs, inforce loads, server tables) | Embedded Go runner (`schema_migrations` table + advisory lock) | **Authoritative production runner** |
| `migrations/clickhouse/` | ClickHouse (`projections` working ledger & tracestore) | `./run_migrations.sh` (`schema_migrations` table, idempotent; `--baseline` for existing servers) | **Active** |
| `migrations/*.sql` | PostgreSQL (initial schema + Chart of Accounts seeds) | Manual `psql` application & Rust integration test harnesses (`insurance-core/tests/`) | **Legacy / manual** — Chart of Accounts consolidation into a single canonical seed is tracked in [#324](https://github.com/rips-rs/rips/issues/324) |

## Notes

- **Strict PostgreSQL ownership boundary (no circular dependencies):**
  - `rips-server/internal/database/migrations/` owns Go-managed server and inforce tables (`jobs`, `workers`, `run_sets`, `inforce_loads`, `inforce_policies`, `inforce_va`, `inforce_fund_buckets`; note `inforce_ul` from migration `006` is retained for backwards compatibility but currently unused by the engine). Never alter root-owned ledger tables (`transactions`, `journal_entries`, `chart_of_accounts`, `blocks`) from Go migrations — enforced by `TestEmbeddedGoMigrations_DecoupledAndNoManualBeginCommit`.
  - `migrations/*.sql` owns the core accounting schema (`chart_of_accounts`, `blocks`, `policies`, `projection_runs`, `transactions`, `journal_entries`, and CoA seeds). Do not add new server/coordination tables here.
- **ClickHouse credentials:** `migrations/clickhouse/run_migrations.sh` reads connection settings from `~/.clickhouse-client/config.xml` (or `config.yaml`) and does not pass `--password` on the command line (see `AGENTS.md §6`).
