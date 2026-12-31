# Architecture

How the system is put together. Read [`system_overview.md`](system_overview.md) first;
the other docs zoom into specific subsystems.

- [system_overview.md](system_overview.md) — transaction model, projection engine,
  product libraries, reinsurance, end-to-end data flow
- [core_library_layering.md](core_library_layering.md) — `actuarial-math` building
  blocks called by product implementations; layering rules
- [chart_of_accounts.md](chart_of_accounts.md) — the eight-digit AA-BB-CC-DD
  numbering standard, the chart as coded, the legacy crosswalk, and the ASC 944
  reference taxonomy as an appendix
- [projection_to_ledger.md](projection_to_ledger.md) — how a computed value
  becomes a posting: the item inventory, mapping file, counterparts, suspense,
  sub-accounts, emitters, presentation, and the gates that prove it
- [value_capture.md](value_capture.md) — GAAP (ASC 944 / LDTI) findings read
  against what the projection computes: UL income statement, expenses, DAC
- [statutory_accounting.md](statutory_accounting.md) — NAIC APPM conformance: the
  statutory posting rule for every cash-flow category, status against SSAP 51R /
  61R / 71 / 7 / 49, and the ranked gaps
- [database_schema.md](database_schema.md) — PostgreSQL books-of-record schema
  (chart of accounts, inforce data, run manifests)
- [error_and_warning_logging.md](error_and_warning_logging.md) — direction-change
  detection, per-policy diagnostics, threshold monitoring
- [policy_year_vs_calendar_year.md](policy_year_vs_calendar_year.md) — bookkeeping
  conventions when projection months don't align with policy anniversaries
