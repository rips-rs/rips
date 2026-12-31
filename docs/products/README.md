# Products

Product specifications and configuration references.

## Product Specifications

- [universal_life.md](universal_life.md) — Universal Life product family
  (standard UL, GUL/NLG, IUL, VUL, SUL): named cycles and unified march,
  charges, tiered/banded COI, negative AV & uncollectable charges, basic &
  enhanced NLG (shadow accounts, CG buckets), indexed crediting, separate
  accounts, policy loans, IRC §7702, new-money crediting, and behavior overlays
- [variable_annuity.md](variable_annuity.md) — variable annuity on the
  deferred-annuity chassis: month order, growth convention, rebalancing, GLWB
  rider, mapping-file declaration, separate-account buckets, and annuity
  accounts
- [fixed_annuity.md](fixed_annuity.md) — fixed deferred annuity (MYGA /
  declared-rate) on the deferred-annuity chassis: locked guarantee period,
  post-guarantee credited rate floored at GMIR, MGSV floor, declaration, and
  accounts
- [fixed_life.md](fixed_life.md) — schedule-based fixed life (`term_life` and
  plain `whole_life`): mapping-file declaration, monthly mechanics, net level
  premium reserves, and accounts
- [iswl.md](iswl.md) — interest-sensitive whole life: `iswl` mapping
  parameters, inforce columns, fund month and reserve, and accounts
- [par_wl.md](par_wl.md) — participating whole life: `par_wl` mapping
  parameters and five bases, inforce columns, dividend and options, reserve and
  dividend liability, and accounts
- [policy_loans.md](policy_loans.md) — policy loans on plain WL, ISWL, and par
  WL: `loan_rate`, inforce columns, utilization, overloan, and accounts

## External Reference Cells

- [lifelib_va_us_s.md](lifelib_va_us_s.md) — shared VA reference cell: one
  contract declared identically in RIPS and lifelib's `uslib` model, verified
  agreements, and intentional differences
- [lifelib_myga_us_s.md](lifelib_myga_us_s.md) — shared MYGA fixed-annuity
  reference cell against lifelib's `uslib`

## Configuration References

- [product_toml_reference.md](product_toml_reference.md) — TOML schema for
  declaring UL/GUL/IUL/VUL/SUL products (`data/products/*.toml`)
- [assumption_toml_reference.md](assumption_toml_reference.md) — TOML schema
  for assumption bundles (`data/assumptions/use-cases/*.toml`) and reusable
  components (`data/assumption-components/`): discount modes, earned rates,
  mortality, lapse, expenses, inflation, commissions, and consumed vs.
  schema-only status
- [projection_assumptions_reference.md](projection_assumptions_reference.md) —
  TOML schema for run-wide UL policyholder behavior overlays
  (`data/projection-assumptions/*.toml`): premium strategy, withdrawal rate,
  loan utilization rate, lapse prevention, and premium suspension
- [reinvestment_config_reference.md](reinvestment_config_reference.md) — TOML
  schema for asset reinvestment (`[reinvestment]` in `RunConfig`): asset-class
  registry, AG 53 net yield & PHNY diagnostics, scenario-spliced spreads,
  cash-flow structures, MV liquidation & BMA constraints, and dynamic
  duration-targeting allocation
