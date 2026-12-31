# Specs

Self-contained single-file feature or capability specifications. These describe
what something should do at a contract level, distinct from the design notes in
[`../design/`](../design/) (which capture how and why) and the multi-file
per-feature specification folders under [`../../spec/`](../../spec/)
(`scope.md`, `requirements.md`, `design.md`, `tasks.md`).

- [git_source_provenance.md](git_source_provenance.md) — git-backed data
  provenance contract: how engine inputs are pinned to commits and verified
- [rila.md](rila.md) — Registered Index-Linked Annuity (RILA) contract and AG 54
  buffer/floor/cap crediting specification
- [va_rider_extensions.md](va_rider_extensions.md) — composable variable annuity
  rider primitives (growth rules, fee bases, GMDB, GLWB/GMWB, GMAB, GMMB, GMIB)
  and accounting/storage contract validated against the 38K VAMC benchmark
