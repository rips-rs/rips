# TOML Field Locator

"Where does X belong?" — alphabetical lookup for the most common
fields and concepts an actuary will reach for when setting up a
projection. For the conceptual model, see the [[Configuration Guide]].
For an end-to-end walkthrough, see [[Building Your First Projection]].

The four artifacts:

| Tag | Artifact | Lives in |
|----|----------|----------|
| **PROD** | Product TOML | `data/products/*.toml` |
| **BUND** | Assumption Bundle | `data/assumptions/use-cases/*.toml` |
| **RUN**  | Run Config | `data/configs/*.json` |
| **OVL**  | Projection-Assumptions Overlay (optional) | `data/projection-assumptions/*.toml` |

If you're authoring against a **legacy** assumption file (still living
at `data/assumptions/*_2025Q1.toml` at the directory root), the
"BUND" entries map to inner basis blocks (`[statutory]`,
`[best_estimate]`, …) of the multi-basis file rather than to
standalone bundle files. The two shapes coexist during the rollout
window; see [[Configuration Guide]] for the transition story.

---

## Lookup table

| What you want to set | Artifact | Section / field | Notes |
|---|---|---|---|
| Account value rollforward steps | PROD | `cycle_steps` (optional override) | Engine default order is usually right; only override if your product needs an unusual sequence |
| Acquisition cost (acquisition expense to the company) | BUND | `[[expenses.items]]` with `deferrable = true` | Tag deferrable for GAAP DAC eligibility |
| Adjustment chain on mortality (company experience, regulatory margin, flat extras) | BUND | `[[mortality.adjustments]]` | Applied in declaration order; default multiplicative-first |
| Adjustment chain on lapse base | BUND | `[[behavior.lapse.base.adjustments]]` | Same shape as mortality adjustments |
| AIRG scenario set | RUN | `scenario_file` / `scenario_set` references in run config | Connects to `data/scenarios/` files |
| Banded COI (NAAR-selected single-band) | PROD | `[banded_coi]` block | Mutually exclusive with `[tiered_coi]` |
| Base lapse table | BUND | `[behavior.lapse.base] table = "..."` | Forward-looking only; inforce history is separate |
| Behavior overlays per run (premium strategy, withdrawals, loans, lapse prevention) | OVL | top-level keys in the overlay | Canonical home for behavior toggles during the bundle rollout |
| Best-estimate vs prudent-estimate margins | BUND | `[[mortality.adjustments]]`, `[[expenses.adjustments]]`, `[[behavior.lapse.base.adjustments]]` | Margins are rows alongside experience adjustments; named conventionally (e.g. "VM-20 §9 Mortality Margin") |
| Bundle effective period | BUND | `effective_start`, `effective_end` (root) | Latest `effective_start ≤ issue_date` wins on resolve |
| Bundle id (the unique handle) | BUND | `bundle_id = "..."` (root) | Must match `^[a-z][A-Za-z0-9_]*$`; convention: `<purpose>_<vintage>` (e.g. `pricing_2025Q1`) |
| Cap on credited rate | BUND | `[credited_rate] cap = ...` | Applies after strategy; floor enforced separately from product TOML |
| CG bucket configuration | PROD | `[cg_bucket]` block | Three-bucket continuation guarantee, including annual charge |
| Commission rates | BUND | `[[commissions.items]]` | Always a percentage-of-premium basis; `deferrable` flag for DAC |
| Contract data source (CSV or PostgreSQL) | RUN | `contract_file` or PostgreSQL `[contract_source]` block | Decides where inforce comes from |
| Credit spread tables | RUN | `credit_spread_file`, `credit_spread_ultimate_file`, `credit_spread_grading_months` | Asset-side, graded mean reversion |
| Credited rate floor (guaranteed minimum) | PROD | `[product] guaranteed_interest_rate = ...` | Engine invariant; cannot be overridden from a bundle |
| Credited rate strategy (`SpreadOffEarned`, `Portfolio`, `Indexed`, …) | BUND | `[credited_rate] strategy = "..."` | Strategy + spread + cap + smoothing all live here |
| CVAT / GPT (§7702) parameters | PROD | `[tax_qualification]` | NSP table, statutory rate, GLP/GSP tables |
| Dampening lag / smoothing for credited rate | BUND | `[credited_rate] smoothing_lag_months = N` | Months of lag from earned to credited |
| DB option (`LevelA` / `IncreasingB`) constraints | PROD | `[constraints] db_options`, `default_db_option` | What values inforce records can carry |
| Decrement adjustment ordering | BUND | `[mortality] adjustment_order = "..."` | `multiplicative_first` (default), `additive_first` or `sequential`. Also settable on a mortality component, which carries its own order into the bundle. Mortality only — lapse and expense adjustments apply in declaration order. The legacy basis block carries the same key |
| Deferrability tag (GAAP DAC eligibility) | BUND | `deferrable = true/false` on `[[expenses.items]]` and `[[commissions.items]]` | Drives DAC capitalization downstream |
| Discount rate for reserves / PVs | BUND | `[discount] rate = ...` | Annual; one per bundle |
| Dynamic lapse formula | BUND | `[behavior.lapse.dynamic]` | **Schema-only in v1** — accepted by loader, not yet executed by engine |
| Earned-rate override (vector or flat) | BUND | `[earned_rate]` | Optional; bypasses ALM portfolio-derived earned rate for verification / illustration |
| Index return series (IUL segments) | BUND | `[index_returns.<index>]` | `monthly = [...]` by policy month or `annual = x`; read on the current basis only; a scenario run's equity path wins |
| Indexed crediting ladder (holding rate, strategies: term / cap / participation / floor / allocation) | PROD | `[indexed_crediting]`, `[[indexed_crediting.strategies]]` | Its presence makes the product an IUL; `index_map` names the scenario asset class per index |
| Effective period (when a bundle applies) | BUND | `effective_start`, `effective_end` (root) | See bundle effective period |
| Engine version pin | (not configured) | Resolved from build at run time | Recorded on the run manifest for reproducibility |
| Expense — to the company (acquisition, maintenance, claim, overhead) | BUND | `[[expenses.items]]` | Tagged with `deferrable`, `inflates`, optional `year_range` |
| Expense margin (VM-20 §9.E uplift) | BUND | `[[expenses.adjustments]]` | Multiplicative; applies across all expense rows |
| Expense ratio in VUL (M&E + fund expenses) | PROD | `[[charges]]` (M&E, fund expenses) | Charged to the policyholder via separate-account mechanics |
| Face amount range constraints | PROD | `[constraints] face_amount = [min, max]` | |
| Floor rate (credited rate minimum) | PROD | `[product] guaranteed_interest_rate` | See credited rate floor |
| Guaranteed COI table | PROD | `[[rate_table_mappings]]` with `basis = "Guaranteed"` | Separate from current COI when they differ |
| GPT vs CVAT test selection | PROD | `[tax_qualification] test = "GPT"` or `"CVAT"` | |
| Hurdle rate (pricing) | BUND | `[discount] rate = ...` | Same field; pricing studies typically set this higher than statutory |
| Index strategy parameters (IUL) | BUND | `[credited_rate.indexed]` with `index`, `participation`, `cap`, `floor` | Required when `strategy = "Indexed"` |
| Inflation rate for expenses | BUND | `[inflation]` (Flat / Vector / Scenario) | Applies to expense rows with `inflates = true` and dollar-basis units |
| Inforce file path | RUN | `contract_file` | Resolved relative to repo root |
| Inforce loan balance | INFORCE | inforce CSV column | History, not assumption |
| Issue-age range constraints | PROD | `[constraints] issue_age = [min, max]` | |
| Lapse-prevention premium top-up | OVL | `[lapse_prevention] max_annual_top_up = ...` | *Or* BUND `[behavior.premium_funding] lapse_prevention_top_up = true` — both work; overlay is the canonical home for now |
| Lapse shock (end-of-surrender-charge spike) | BUND | `[behavior.lapse.shock]` with `policy_year`, `multiplier` | |
| Lapse table (forward-looking) | BUND | `[behavior.lapse.base] table = "..."` | See base lapse table |
| Loan utilization (block-level assumption) | OVL | `loan_utilization_rate = ...` | Inforce loan balances override at inception; overlay sets the going-forward rate |
| Mortality table reference | BUND | `[mortality] table = "..."` | Resolved against the rate-table registry |
| Generational mortality improvement | BUND | `[mortality] improvement = { scale = "...", base_year = N }` | Names a scale set under `data/tables/improvement/`; improves the table from `base_year` to the calendar year each policy attains each age. Also settable on a mortality component. Not the same as the internal `TrendProjection` adjustment, which is by policy year |
| New-money rate buckets (UL vintage crediting) | (UL-specific) | TBD per implementation | See NewMoneyRateBucket in actuarial-math |
| NLG schedule | PROD | `[enhanced_no_lapse_guarantee]` block | Premium-funding NLG; shadow-account NLG is separate spec. `guarantee_period` required |
| Minimum Monthly Premium guarantee | PROD + inforce | `[basic_no_lapse_guarantee]` block; `minimum_monthly_premium` inforce column | Standard-UL provision, at most 60 months; the inforce amount wins over the product table |
| Outer-loop assumption bundle | RUN | `outer_loop_assumption_bundle = "..."` | Defaults to product's `best_estimate` → `statutory` |
| Per-basis bundle override (one-off) | RUN | `basis_overrides = { ... }` map | Overrides the product's `[[valuation_bases]]` default per basis |
| Per-NAR expense allocation | BUND | `[[expenses.items]] basis = "PerNAR"` | Dollar basis — inflates |
| Per-thousand-of-face expense | BUND | `[[expenses.items]] basis = "PerThousand"` | Dollar basis — inflates |
| Persistency of premium funding | BUND | `[behavior.premium_funding.persistency] table = "..."` | **Schema-only in v1** for the table lookup |
| Policy fee (charged to policyholder) | PROD | `[[charges]]` with `name = "policy_fee"` | |
| Premium load (charged to policyholder) | PROD | `[[charges]]` with `basis = "PercentOfPremium"` | |
| Premium-funding pattern (Single / Scheduled / PayToTarget / MaintainNLG / StopAtYear) | BUND | `[behavior.premium_funding] pattern = "..."` | **Mostly schema-only in v1** (the `lapse_prevention_top_up` flag is wired) |
| Premium strategy (level / nlg_minimum / solve_to_maturity) | OVL | `premium_strategy = { kind = "..." }` | Canonical home; ProjectionAssumptionsFile parses this today |
| Projection date | RUN | `projection_date = "YYYY-MM-DD"` | Valuation date for the run |
| Projection horizon | RUN | `projection_months = N` | Total months to project forward |
| Rate-table mapping (which CSV for COI / unit load) | PROD | `[[rate_table_mappings]]` | Categorical dimensions (Gender, Risk_Class) for table selection |
| Reinsurance treaty | PROD | (treaty config block; treaty-type dependent) | `find_treaty_for(product_code)` lookup |
| Run name (label for the dashboard) | RUN | `run_name = "..."` | |
| Sales inducement (extra credited bps above declared rate) | BUND | `[[credited_rate.inducements]]` with `amount`, `year_range`, `deferrable` | **Not** a commission — extra credited rate; DSI-eligible when `deferrable = true` |
| Scenario-driven inflation (CPI emitted by the scenario set) | BUND | `[inflation] mode = "Scenario"` | Requires CPI emission from the active scenario; else validation error — switch to `Vector` |
| Scenario set | RUN | scenario-file references | Multi-scenario runs via `run-scenarios` subcommand |
| Shadow-account NLG | PROD | `[shadow_account]` block (one per account) | Multiple shadow accounts per policy supported (2–3 common in industry) |
| Solve-to-maturity premium | OVL | `premium_strategy = { kind = "solve_to_maturity" }` | |
| Spread on credited rate | BUND | `[credited_rate] spread = ...` | Required when `strategy = SpreadOffEarned` or `SpreadOffNewMoney` |
| Substandard tapering (rating decay above pivot age) | PROD | `[substandard_tapering] pivot_age`, `decay_ratio` | Geometric taper toward standard at terminal age |
| Surrender charge schedule | PROD | `[surrender_schedule]` | `is_percentage`, `charges = [...]` per year |
| Surrender utilization (partial withdrawals) | OVL | `withdrawal_rate = ...` | Block-level uniform rate; per-policy inforce overrides at inception |
| Target premium (used in commission base) | (per policy) | Computed from inforce / illustration | Not a TOML field — derived |
| Tiered COI (marginal-bracket NAAR slicing) | PROD | `[tiered_coi]` block | Mutually exclusive with `[banded_coi]` |
| Trace audit policies (which policies emit calculation traces) | RUN | `audit_set = [...]`, `tracestore` block | See tracestore documentation |
| Valuation method library entry | PROD | `[[valuation_bases]] method = "..."` | Resolved against `data/valuation-methods/library.toml` |
| VUL asset class allocation | (per policy) | inforce data | Allocation lives on the policy, not in TOML |
| Variable annuity (M&E, admin, surrender-charge schedule, free-withdrawal %, GMDB, option menu, default allocation) | MAP | `[products.<CODE>] kind = "variable_annuity"` + `[products.<CODE>.params]` in `config/product_mappings.toml` | No product TOML; the inforce `product_id` is the code. See `docs/products/variable_annuity.md` |
| Variable annuity withdrawal utilization | BUND | `[behavior.withdrawals] utilization = ...` | Consumed by the VA's elective withdrawal only |
| VUL return assumption | BUND | `[credited_rate]` with scenario-derived returns, or — for verification — `[earned_rate]` vector | |
| Withdrawal rate | OVL | `withdrawal_rate = ...` | See surrender utilization |
| Withdrawals amount kind (PercentOfAV / FixedAnnual / RMD) | BUND | `[behavior.withdrawals.amount] kind = "..."` | **Schema-only**: the VA reads the section's `utilization` alone; `amount` is unread by every product |
| §7702 (CVAT / GPT) | see CVAT / GPT entries | — | — |
| §9 margins (VM-20) | see Best-estimate vs prudent-estimate margins | — | — |

---

## Common confusions

A few pairs that frequently get tangled up:

**Policy charges vs. company expenses**
The product TOML's `[[charges]]` are amounts the policyholder pays
*to* the insurer (premium load, unit load, policy fee). The bundle's
`[[expenses.items]]` are amounts the insurer pays *out* (underwriting,
admin, recordkeeping, claim handling). Both are sometimes called
"expenses" colloquially; in TOML they are deliberately separate
because they sit on opposite sides of the cash flow.

**Commissions vs. sales inducements**
Both reward the agent's sale, but they live in different places.
Commissions are direct payments to the agent (`[[commissions.items]]`
in the bundle). Sales inducements are extra credited rate paid to
the policyholder above the strategy result
(`[[credited_rate.inducements]]` in the bundle). For GAAP, the
"excess over normal" portion of each is deferrable (DAC for
commissions, DSI for inducements) — RIPS tracks the `deferrable`
flag on every row.

**Forward-looking lapse vs. inforce lapse history**
The bundle's `[behavior.lapse.base]` describes what the engine
*assumes* about future lapse rates. Past lapses are not in any TOML
— they affect the inforce record (which policies are still in
force) and never an assumption.

**Premium funding pattern vs. premium strategy**
Both describe how premiums will be paid going forward. Today they
overlap: the bundle's `[behavior.premium_funding]` pattern is
mostly schema-only, and the projection-assumptions overlay's
`premium_strategy` is the canonical home for the four values the
engine consumes (`level`, `nlg_minimum`, `solve_to_maturity`).
Treat the overlay as authoritative until the bundle's section is
fully wired in a later rollout step.

**Floor rate vs. credited rate**
The product TOML's `guaranteed_interest_rate` is an *invariant*
— the engine never credits less, regardless of what a bundle says.
The bundle's `[credited_rate]` strategy operates *above* that
floor; sales inducements add *on top* of the floored rate.

---

## Related pages

- [[Configuration Guide]] — the four-artifact model in depth
- [[Building Your First Projection]] — end-to-end walkthrough
- [[Glossary & Account Codes]] — actuarial terms and ledger conventions
