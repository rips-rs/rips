# Reinvestment Configuration Reference

Covers the `reinvestment` run-config section: strategy selection
(reinvest-config, roadmap R1), the asset-class registry with AG 53
net-yield discipline and PHNY review diagnostics (reinvest-asset-classes,
roadmap R2), scenario-spliced spread betas with the NAER consistency
check (reinvest-scenario-yields, roadmap R3), per-class cash-flow
structures — floating, amortizing, PIK (reinvest-cash-flow-structures,
roadmap R4), market-value forced sales with realized G/L and the BMA
unsellable constraint (reinvest-liquidation, roadmap R5), and the dynamic
allocation layer — scenario-state rules + liability-duration targeting that
steer where new money goes (reinvest-dynamic-strategy, roadmap R6 — the
final stage). Specs:
[spec/reinvest-config/](../../spec/reinvest-config/),
[spec/reinvest-asset-classes/](../../spec/reinvest-asset-classes/),
[spec/reinvest-scenario-yields/](../../spec/reinvest-scenario-yields/),
[spec/reinvest-cash-flow-structures/](../../spec/reinvest-cash-flow-structures/),
[spec/reinvest-liquidation/](../../spec/reinvest-liquidation/),
[spec/reinvest-dynamic-strategy/](../../spec/reinvest-dynamic-strategy/);
roadmap: [spec/reinvestment-roadmap.md](../../spec/reinvestment-roadmap.md).

The section is serde-format-agnostic: JSON on the engine run-config boundary,
TOML via the run-set upload. Requires `asset_model = "bond_portfolio"` —
configuring reinvestment on a simple-asset-model run is a validation error.
Absent section ⇒ legacy fixed-threshold reinvestment, byte-identical to
pre-feature runs.

## Annotated example (TOML, run-set `[base]` shape)

```toml
# ── Strategy selection (R1) ──────────────────────────────────────────
# default applies to every affinity group without an override;
# [reinvestment.overrides.<product_key>] overrides per group.
[reinvestment.default]
cash_target = { MonthsOfOutflow = { months = 3.0 } }
purchase_rating = "2"            # legacy buckets: spread-table pricing
purchase_asset_class = "Corporate"
minimum_cash = 10000.0

# Allocation drives purchase tenors (and, with `class`, the asset class).
# Weights must sum to 1.0. A bucket without `class` is a "legacy bucket":
# priced at curve + CreditSpreadTable(purchase_rating, purchase_asset_class).
[[reinvestment.default.allocation]]
tenor_months = 60
weight = 0.6
class = "direct_lending"         # must exist in [reinvestment.asset_classes]

[[reinvestment.default.allocation]]
tenor_months = 120
weight = 0.4                     # legacy bucket

# ── Asset-class registry (R2) ────────────────────────────────────────
# Calibration lives HERE, not in the engine (the engine never fits
# parameters). Sources: research/reinvestment/yield-sourcing-framework.md
# §1 (entry-spread baselines) and §4 (AG 53 risk adjustment):
#   - middle-market direct lending: ~125–250+ bps pick-up over comparable
#     public corporates (global direct-loan medians ~544 bps over base)
#   - ABF: reference indices ~300+ bps annual excess vs the Agg
#   - infrastructure debt: high-200s–low-300s bps over risk-free;
#     Moody's 1983–2024: 5y default 0.8% (vs 9.7% corporate),
#     recovery 67% (vs 56%)
# entry_spreads are DECIMAL spreads over the scenario base (treasury)
# curve, linearly interpolated between tenors, flat outside.
[reinvestment.asset_classes.direct_lending]
rating = "3"
entry_spreads = [
  { tenor_months = 60,  spread = 0.0225 },
  { tenor_months = 120, spread = 0.0250 },
]
# AG 53 fields are REQUIRED — a class cannot be configured gross-only.
# Y_net = Y_gross − p_default·(1 − recovery) − investment_expense
p_default = 0.020                # annual default probability
recovery = 0.55
investment_expense = 0.0035      # annual sourcing/management expense
equity_like = false              # PHNY: 3% net-spread test applies
liquidity_tier = "restricted"    # consumed by R5's BMA constraint
# ── Scenario splicing (R3) — all optional ─────────────────────────
# spliced = clamp(entry_spread + spread_beta × (S_t − S_0), floor, cap)
# against the scenario's public-credit series. Calibrate beta externally
# (framework §2 — historical sensitivity to public corporate spreads).
spread_beta = 0.8                # 0.0 (default) = static R2 pricing
# spread_floor = 0.005           # default 0.0 (no negative all-in spread)
# spread_cap = 0.06              # default uncapped

# Optional PHNY threshold overrides (sensitivity only — defaults are the
# AG 53 regulatory constants 3% / 7%):
# [reinvestment.phny]
# net_spread_max = 0.03
# net_yield_max = 0.07
```

The same structure in JSON (engine run config): the section nests under
`"reinvestment"` with identical keys; see
`tests/engine_integration.rs::class_reinvestment_section` for a worked JSON
example.

## What each purchase records (AG 53 audit trail)

Every reinvestment purchase stamps the holding with `purchase_spread`,
`purchase_month`, and — for class buckets — `default_charge`
(`p_default × (1 − recovery)`) and `expense_charge`, so the net yield
decomposition is reconstructable per holding with no recomputation. The
asset model's earned rate deducts each holding's charges, so crediting and
NAER comparisons see **net** yield on class purchases.

## PHNY review thresholds

At run setup, every configured `(group, class, allocated tenor)` is tested:
net spread > 3% (non-equity-like) or all-in net yield > 7% (equity-like, at
the month-0 curve). Crossings are **review triggers, never errors** — the
run proceeds; the actuary owes documented rationale (AG 53). They surface as
`PHNY[...]` progress warnings, Warning diagnostics
(`PhnyReviewThreshold`), the manifest's `phny_flags` map, and the portal
run-detail "AG 53 PHNY Review" section.

## Scenario-spliced spreads (R3)

When a class declares a non-zero `spread_beta`, its purchase spread moves
with the scenario's public-credit series (`MonthlyEconomicData.credit_spread`):

```
spliced(t) = clamp(entry_spread(tenor) + β × (S_t − S_0), floor, cap)
```

The baseline `S_0` is the series value at the **first ALM month of each
scenario**, captured per block × scenario — in a sweep, every scenario
splices against its own starting credit environment. The recorded
`purchase_spread` on each holding is the spliced value, so the AG 53 audit
trail prices exactly what was bought.

**Inertness note:** on paths whose credit series is static — the synthetic
single-projection scenario (constant 0.01) and AIRG sweeps (flat
`--credit-spread`) — the delta is zero and beta is harmlessly inert. The
series moves under a Model-A stochastic-credit scenario set
(`ScenarioConfig.credit`); the beta-active behavior is integration-gated
through `ScenarioRunner` (spec NFR-002). The derived-assumptions signal arm
is deferred until GOES feeds the outer loop (decision
`impl-reinvyields-001`).

### Purchase-time PHNY (R3 addendum)

With moving spreads, the setup-time PHNY evaluation is no longer complete:
each **class purchase** is therefore re-tested at its spliced values. First
crossings per (class, tenor) per portfolio are recorded as Warning
diagnostics (with the crossing month) and merged into the manifest's
`phny_flags` map, keyed `"<block>/<class>@<tenor>mo (month <m>)"`. In a
sweep, identical crossings collapse to one entry; scenarios that disagree on
the measured value get an `s<idx>:` prefix. The portal's "AG 53 PHNY
Review" section renders both setup-time and purchase-time entries.

## Cash-flow structures (R4)

Each class declares the structure its purchases take
(`structure.kind`, default `bullet` — exactly the R2/R3 behavior):

```toml
# Floating-rate (direct lending): coupon = scenario short rate + the margin
# locked at purchase (= the R3-spliced spread). Re-marks every reset.
[reinvestment.asset_classes.direct_lending.structure]
kind = "floating"
reset_interval_months = 3        # 1 = monthly, 3 = quarterly

# PIK toggle (bullet/floating only): `fraction` of the coupon capitalizes
# into principal — always, or only while the short rate exceeds the trigger
# (borrower-stress proxy). Changes CASH timing, never the earned rate;
# maturity repays the grown principal.
[reinvestment.asset_classes.direct_lending.pik]
fraction = 0.25
rate_trigger = 0.06

# Amortizing private credit / ABF: purchases become parameterized MBS-style
# holdings — monthly amortization, rate-sensitive prepayment, CDR/LGD
# defaults with recovery lag (framework §3).
[reinvestment.asset_classes.abf_pool.structure]
kind = "amortizing"
ramp_months = 24                 # CDR seasoning ramp (default 36)
# recovery_lag_months = 12       # default 12
# max_cdr = 0.50                 # default 0.50
[reinvestment.asset_classes.abf_pool.structure.prepayment]
psa_speed = 150.0                # defaults: 100 PSA, refi_sensitivity 1.0,
# refi_rate_tenor = 120          # max_cpr 0.60, burnout 0.5
```

**Single-source default rule (amortizing).** The CDR/LGD model is **derived
from the class's AG 53 fields** — `base_cdr = p_default`, `loss_severity =
1 − recovery` (`p_default = 0` ⇒ no default model); the structure config
overrides only shape parameters (ramp, recovery lag, caps). The
holding-level `default_charge` is recorded as 0.0 on amortizing purchases:
default cost is taken **once**, in the cash flows, not again in the
earned-rate netting. A config cannot set cash-flow default cost different
from the class default cost — that is the point. `investment_expense` still
nets the earned rate on every structure.

**Floater valuation approximation.** Floaters are discounted like fixed
bonds at their current coupon (no discount-margin model). The error is
small for par-reset floaters — the coupon re-marks to the index each
reset — and is documented rather than modeled in v1.

**Forced sales (R5 boundary).** Floating/PIK holdings remain bond holdings
and enter the existing shortest-maturity liquidation like any bond;
amortizing holdings are **not** force-sold — they self-liquidate through
amortization. Sale mechanics, including `liquidity_tier` enforcement,
arrive with R5.

**NAER structure-blindness.** Structures change cash **timing**, not the
AG 53 charge algebra: the class-level `default_charge()` /
`investment_expense` the NAER consistency check compares are untouched by
any structure choice (the amortizing guard zeroes only the holding-level
field).

## Forced sales / liquidation (R5)

Forced sales (negative month-end cash) default to the legacy behavior:
whole bonds at par, shortest maturity first. An explicit subsection opts a
run into market-value execution:

```toml
[reinvestment.liquidation]
priority = "smallest_unrealized_loss"   # | "shortest_maturity" (default)
                                        # | "duration_preserving"
# enforce_liquidity_tiers = true        # BMA unsellable constraint
```

- **Pricing**: each sellable holding is priced once with the same valuation
  spread chain as month-end valuation; a month without a yield curve falls
  back to the par arm even when configured (no market to mark to).
- **Partial sales**: whole holdings sell in priority order until the
  marginal one, which sells fractionally so cash lands at exactly zero —
  par/book/proceeds split proportionally; realized G/L is exact.
- **`duration_preserving` = pro-rata**: the identical fraction of every
  sellable holding sells, preserving the tenor/duration composition exactly
  (liability-duration targeting is R6's).
- **BMA constraint**: holdings whose registry class is
  `liquidity_tier = "stress_unsellable"` are excluded from candidates; when
  the sellable set + cash cannot absorb the stress, a `LiquidationShortfall`
  warning fires and cash stays negative — the projection shows the stress,
  it never errors. `restricted` is recorded but not yet enforced (reserved
  for R6/follow-on semantics such as haircuts or sale delays).
- **Audit trail**: every sale is a `SaleEvent` on the portfolio plus a
  `ForcedSale` diagnostic; the month's net realized G/L lands on
  `block_month_result.realized_gains` and posts as a double-entry
  transaction — gain: DR `A1010 Cash` / CR `R4030 Realized Capital Gains
  (Losses)`; loss reversed. **Ledger boundary:** the P&L leg is the
  transaction; RIPS journals liability flows only, and R5 deliberately does
  not introduce asset-side balance journaling.
- **Boundaries**: amortizing (MBS-type) holdings are never forced-sale
  candidates (they self-liquidate via amortization); floating/PIK holdings
  participate automatically. Liquidation touches neither the AG 53 charge
  algebra nor purchase pricing — PHNY and the NAER check are unaffected.

## Dynamic allocation strategy (R6)

By default the configured ladder buys identically every month. The optional
`[reinvestment.dynamic]` subsection lets scenario state and an asset/liability
duration gap **choose which ladder buys** that month — purchase-tilt only, no
voluntary sales (R5 executes forced sales only). Absent ⇒ the static ladder,
byte-identical to R1–R5.

```toml
[reinvestment.dynamic]
# Ordered scenario rules — FIRST match wins; no match ⇒ the default ladder.
# Each rule's `allocation` is a FULL ladder validated exactly like the
# default (weights sum to 1.0, positive tenors, classes resolve) — the
# authored ladders are the bounds.
[[reinvestment.dynamic.rules]]
name = "recession_credit"                       # unique, non-empty (audit id)
when = { metric = "spread_width", op = "gt", threshold = 0.015 }
allocation = [ { tenor_months = 60, weight = 1.0, class = "ig_public" } ]

[[reinvestment.dynamic.rules]]
name = "low_rates_extend"
when = { metric = "rate_level", op = "lt", threshold = 0.02 }
allocation = [ { tenor_months = 120, weight = 1.0 } ]

# Liability-duration targeting — closes the asset/liability duration gap.
[reinvestment.dynamic.duration_targeting]
band = 0.5                                       # years; > 0
lengthen = [ { tenor_months = 240, weight = 1.0 } ]   # assets too SHORT
shorten  = [ { tenor_months = 24,  weight = 1.0 } ]   # assets too LONG
```

**Metrics** (evaluated per block-month from data already in the purchase
path):

| `metric`       | value                                                        |
|----------------|--------------------------------------------------------------|
| `rate_level`   | the scenario short rate (`economic_data.risk_free_rate`)     |
| `curve_slope`  | `rate_at(120) − rate_at(12)` of the month's curve (10y − 1y, fixed) |
| `spread_width` | the R3 delta `S_t − S_0` (`credit_spread − spread_baseline`; 0 before baseline capture) |

`op` is `gt` or `lt`. Multi-metric conjunctions and custom tenors are
follow-ons.

**Precedence (label-surfaced): duration targeting > scenario rules >
default ladder.** Closing an ALM duration gap outranks a tactical tilt. When
`duration_targeting` is configured *and* a liability duration exists, the
gap `liability_dur − asset_dur` is compared to the band: `> band` (assets too
short) ⇒ `lengthen`; `< −band` ⇒ `shorten`; within the band ⇒ fall through to
the rules, then the default.

**Liability duration source (user design).** The block liability duration is
computed from the **best-estimate inner loop** — at each best-estimate firing
the cash-flow-method dispatch accumulates `Σ t·CF·vᵗ` alongside the PV it
already computes (per-policy Macaulay duration = `tw / PV`, guarded `PV > 0`),
PV-weighted into a block duration and written to the portfolio. The refresh
cadence **is** the best-estimate firing cadence (no extra projection). The
firing writes the duration *after* that month's purchases, so a duration tilt
takes effect the **following** month (documented ordering, consistent with how
earned-rate history flows).

- **Time-0 / pre-first-firing proxy (REQ-522).** Before the first firing the
  portfolio carries no liability duration, so the **asset duration is the
  proxy** — the gap is structurally zero and no duration tilt occurs until a
  real number lands. Asset duration is the MV-weighted duration of the bond
  (Macaulay over the priced cash-flow schedule) and MBS (WAL approximation)
  holdings at the month's curve.
- **No-best-estimate-basis caveat.** Duration targeting requires a basis named
  `best_estimate` running the cash-flow method. A run without such a basis
  never produces a liability duration ⇒ the asset-duration proxy holds
  forever ⇒ `duration_targeting` never tilts (the rules and default still
  apply). This is intentional and documented, not an error.

**Surfacing.**
- The active ladder source is observable: a `DynamicAllocationApplied` Info
  diagnostic fires on selection **changes only** (no monthly spam), naming
  `old → new` source (`default` / `rule:<name>` / `duration_lengthen` /
  `duration_shorten`).
- The audit `mode_label` gains `, dynamic=<n>rules[+dur]` (or `, dynamic=dur`
  when only duration targeting is configured). Unconfigured labels are
  byte-stable with R5.

### Stochastic liability duration (stochastic-liability-duration)

By default the targeted liability duration is the Macaulay duration along the
single deterministic best-estimate path. The optional `stochastic` block makes
it the **mean over inner-loop scenarios**, evaluated scenario by scenario at
each best-estimate firing until the running mean has converged. Absent ⇒
today's behaviour, byte for byte.

```toml
[reinvestment.dynamic.duration_targeting.stochastic]   # optional
tolerance_years = 0.05    # stop when the standard error of the mean is ≤ this
min_scenarios   = 10      # never stop on fewer observations (≥ 2)
max_scenarios   = 200     # never use more; must be ≤ inner_loop.stochastic.num_scenarios
from_month      = 12      # first ALM month that writes the stochastic mean (default 0)
```

**The calculation.** For scenario `s = 1, 2, …` in generated order: project
every in-force policy of the block under `s` (the same scenario credited rate,
VUL asset-class returns and rate-derived proxy the stochastic reserve applies),
PV-weight the per-policy `(pv, duration)` pairs into the block duration
`D[s] = Σ pv·d / Σ pv`, fold it into a running mean, and stop when
`s ≥ min_scenarios` and the standard error `sd(D[1..s]) / √s ≤
tolerance_years`, or at `max_scenarios`. The pass consumes a **prefix of the
scenario set already generated for the reserve** — nothing is regenerated, so
the result is a pure function of `(seed, ALM month, factor state, config)`.

**Handover.** The deterministic duration remains the opening value: firings
before `from_month` write it; firings at and after `from_month` write the
stochastic mean. In a stochastic run the deterministic value did not exist
before this block (the reserve firing skipped the deterministic branch, so
duration targeting never tilted — gap G-1); with the block configured it is
computed at every firing, one extra best-estimate projection per policy, so
the pair is always recorded. Without the block that gap stays open,
deliberately: closing it unconditionally would change existing stochastic
runs.

**Unconverged.** If the pass reaches `max_scenarios` with the standard error
still above tolerance, the mean over `max_scenarios` is written anyway and the
diagnostic flags `converged=false`. Falling back to the deterministic value
would make the written duration discontinuous in the tolerance — worse for a
control loop than a noisier mean.

**Discounting.** Each scenario's cash flows are discounted along that
scenario's own curve **only when the best-estimate basis uses
`derive_from_yield`** (the scenario's valuation-date par curve is bootstrapped
with the same graded spread the deterministic firing applies). Under
`curves_per_step` the firing month's curve is used; under a flat or constant
curve the basis's configured source is kept — the scenario then moves the
cash flows, not the discount curve.

**Cost.** Per firing: one deterministic projection per policy plus
`scenarios_used × policies` best-estimate projections, capped at
`max_scenarios × policies`; no per-scenario buffers. At 100k policies and 200
scenarios that is minutes per firing — fine at annual firings, not at monthly.
Give the best-estimate basis a `Schedule` frequency when this block is on.

**Surfacing.** One `StochasticDurationResolved` Info diagnostic per firing
where the block is configured and a policy was eligible, carrying
`deterministic`, `stochastic_mean`, `standard_error`, `scenarios_used`,
`converged` and `written` (`deterministic` | `stochastic`), at full precision.
The run manifest records the resolved block
(`stochastic_liability_duration`), and the audit `mode_label` gains `+sdur`
(`, dynamic=dur+sdur`, `, dynamic=<n>rules+dur+sdur`).

**Validation.** `min_scenarios ≥ 2`, `min_scenarios ≤ max_scenarios`, finite
positive `tolerance_years`; at run setup `max_scenarios ≤
inner_loop.stochastic.num_scenarios`, and the block is rejected on a run with
no stochastic inner loop rather than left silently inert.

### Par-shift effective duration (stochastic-effective-duration)

The Macaulay duration above is an average **time to payment**. The optional
`effective` sub-block adds a second statistic to the same pass: the **par-shift
effective duration**, a **sensitivity in years** to a parallel shift of the
scenario's par yield curve. Both are reported per firing; the one written back
to the portfolio — the one R6 tilts on — remains the Macaulay mean.

```toml
[reinvestment.dynamic.duration_targeting.stochastic.effective]   # optional
par_shift_bp = 10.0    # parallel par-curve shift, applied both ways (≤ 500)
```

It is nested inside `stochastic` because it reuses that block's
`tolerance_years`, `min_scenarios`, `max_scenarios` and `from_month`, and has no
meaning without them.

**The calculation.** For each scenario the pass already evaluates, every
eligible policy is projected **three** times — under the scenario as generated,
and under two clones with every par tenor shifted `∓Δy` where
`Δy = par_shift_bp / 10 000`. The block value for that scenario is

```
E[s] = (Σ PV(rates down) − Σ PV(rates up)) / (2 · Δy · Σ PV(base))
```

which, because `PV_block(x) = Σ_p PV_p(x)` at every shift, is identically the
PV-weighted mean of the per-policy values — the duration of the block's
aggregate cash-flow vector, with no aggregate carrier needed. `E[s]` is folded
into a second running mean beside `D[s]`.

**Four things the name pins down**, because "effective duration" leaves each of
them open and each changes the number:

- **The par curve is shifted, not the spot curve.** The scenario's
  `yield_curve` holds par yields and the discount curve is bootstrapped from
  them, so the shift lands *upstream* of the bootstrap. On a sloped curve the
  induced spot shift is uneven and exceeds `Δy` at the long end — a parallel par
  shift is not a parallel spot shift, and this statistic is the former.
- **The credit spread is held constant.** The spread comes from the basis and
  the run, never from the scenario, and is identical in all three legs. This is
  a risk-free-rate sensitivity, not an all-in discount-rate one.
- **The derivative is a central difference**, `O(Δy²)`, with no first-order
  bias. Effective *convexity* is one line away from the same three PVs and is
  deliberately not computed.
- **The PV differenced is the prospective PV of net liability cash flows.**
  Hence the second eligibility guard below.

**What the shift moves.** The discount curve, and — through the scenario's
short rate — the credited rate and any behaviour keyed off it. That responsiveness
is what makes the statistic *effective* rather than modified. It does **not**
move VUL separate-account returns (`asset_class_returns` is an equity process;
only the rate-derived proxy fallback responds) or scenario-derived assumptions
sourced from GOES blends, which hold still under the shift. Both are limitations
of this version, not of the arithmetic.

**Two eligibility guards.** The leg refuses to run, with one
`EffectiveDurationSkipped` Warning per firing, rather than produce a number that
would be read as a duration:

1. The best-estimate basis must discount `derive_from_yield`. Under any other
   spec the scenario's curve never reaches the discounting, so a shifted
   scenario would move the cash flows and not the discount factors — the ratio
   would measure behaviour alone while wearing the name "duration".
2. The basis's reserve must be **linear in the cash flows**. A `MaxOf` reported
   rule, a CSV or tabular floor, a deficiency overlay, a non-`Unity` adequacy
   selector or a `Cte` aggregation puts a maximum or a tail statistic where the
   PV belongs, and the difference of two maxima across shifted legs is zero
   wherever the same component binds and a jump wherever the binding component
   switches. Note this admits the ordinary case: a `CashFlowMethod` recipe is
   linear and is accepted.

**It cannot move the answer.** The stop decision is driven by the Macaulay
running mean alone. Turning this block on leaves the value written to
`liability_duration` and the number of scenarios consumed **bitwise identical**;
it costs projections and nothing else. The consequence is that the effective
mean may be reported unconverged — its `converged` flag is its own standard
error against the same tolerance, not a stop condition — and its
`scenarios_used` can be lower than the Macaulay pass's, since a scenario whose
shifted legs failed is skipped for this statistic alone.

**Cost.** Three times the pass's projections: `P + 3 × scenarios_used × P` per
firing against `P + scenarios_used × P` without it. The
`Schedule`-frequency recommendation above applies with three times the force.

**Surfacing.** One `ParShiftEffectiveDurationResolved` Info diagnostic per
firing where the leg ran, carrying `effective`, `standard_error`,
`scenarios_used`, `converged`, `par_shift_bp` and the `macaulay` mean beside it,
at full precision. The existing `StochasticDurationResolved` event is unchanged.
The manifest line gains `; par_shift_bp=…`, and the audit `mode_label` gains
`+edur` inside the `+sdur` segment (`, dynamic=dur+sdur+edur`).

**Do not substitute one for the other.** The two numbers share a unit and
nothing else. Reading the par-shift value as an average time to payment, or
feeding it to duration targeting in place of the Macaulay mean, changes the
meaning of the tilt — and would need an asset-side duration measured the same
way to be comparable at all. That is deliberate future work, not a config
switch.

### Key-rate duration vector (key-rate-duration)

The par-shift effective duration above is one number for the whole curve. The
optional `key_rate` sub-block decomposes it **by tenor**: one sensitivity per par
node, answering *which part of the curve* the liability is exposed to — the question
a hedge actually answers.

```toml
[reinvestment.dynamic.duration_targeting.stochastic.key_rate]   # optional
shift_bp = 10.0    # one tenor at a time, applied both ways (≤ 500)
```

There is no tenor list. The tenors are the nodes the scenario's own curve carries
(`[3, 12, 24, 60, 120, 360]` months as standard): a key rate the curve does not carry
cannot be shocked, and one it does carry must be, or the vector has a hole the
reconciliation absorbs silently.

**Cost, and where it runs.** The vector is computed on **one scenario per firing**,
not across the convergence pass — `2K+1` projections per policy, 13 at six tenors,
**flat in `max_scenarios`**. Riding the convergence loop would have multiplied that by
`n*`: 260M projections against 1.3M at 100k policies and 200 scenarios. A hedging
exposure profile is read at a point in time, so a converged mean per tenor is a much
larger bill for a number nobody tilts on.

**The shape is a tent — except at the ends, where it is a plateau.** Shifting one par
node and letting the bootstrap's linear interpolation do the rest *is* the tent: a
point between the shocked node and its neighbour picks up a linearly decaying share,
a point past the neighbour picks up none. But the interpolation flat-extrapolates
below the first node and above the last, so:

- the **3m** key rate carries every shorter point, and
- the **30y** key rate carries every *longer* one.

For a block with cash flows past thirty years the 30y entry is the **whole long end**,
not a thirty-year bucket. Read the vector as six buckets and you will misread the last.

**The short end behaves differently on purpose.** Only the shortest-tenor leg moves
the scenario's short rate, by the full shift; every longer leg leaves it alone. That
follows from the same flat extrapolation — the shock reaches tenor 0 only from the
first node — and it is what makes the six shocks sum to exactly one parallel shock,
so `Σ Dur_k ≈ Dur_parallel` is an identity rather than a coincidence.

The consequence is visible in the numbers and surprises people: **the short-end entry
is usually negative, often large.** It is the only leg carrying the crediting
response, and a higher credited rate grows the account value, grows the benefits and
*raises* the liability PV — the opposite sign to discounting. On a representative UL
fixture:

| tenor | duration | driven by |
|---|---|---|
| 3m | **−4.45** | crediting response |
| 1y | 0.05 | |
| 2y | 0.35 | discounting |
| 5y | 2.19 | discounting |
| 10y | 2.50 | discounting |
| 30y | **0.00** | no cash flow past the horizon |

The parallel duration for that same block is **0.64**. It nets the crediting response
against discounting and reports a small positive number — telling you nothing about
either, and unable to tell you the block has no exposure past its projection horizon.
That is the decomposition earning its keep.

**Reconciliation.** `Σ Dur_k` agrees with the parallel effective duration to ~2e-4
relative when both are taken on the **same scenario**. The residual is the bootstrap's
non-linearity: the identity is exact in the par curve, and `bootstrap_par_to_spot`
solves each coupon-grid node against the discount factors already fixed by the shorter
ones, so summed par shifts and summed spot curves differ at second order. If that gap
ever widens, suspect the short-rate rule or a tenor that stopped being shocked before
suspecting the tolerance.

**Surfacing.** One `KeyRateDurationsResolved` Info per firing, carrying every tenor,
the sum, and the parallel mean. **`sum` and `parallel_mean` are on different bases** —
the vector is one scenario, the mean is converged over the scenarios the pass consumed
— and the event says so, because adjacent numbers that differ by a few percent
otherwise read as a broken decomposition. The manifest line gains
`; key_rate_shift_bp=…`; `mode_label` gains `+krd`.

**Diagnostic only**, for the same reason the parallel statistic is: a key-rate
*target* would need an asset-side key-rate vector to compare against.

### Which duration R6 targets (asset-effective-duration)

Duration targeting compares a liability duration against an asset duration. Both are
**Macaulay** by default — a PV-weighted average time to payment. The optional
`statistic` switch makes both **par-shift effective** instead.

```toml
[reinvestment.dynamic.duration_targeting]
statistic = "effective"    # "macaulay" (default) | "effective"
band      = 0.5
# ... lengthen / shorten ladders as before

[reinvestment.dynamic.duration_targeting.stochastic.effective]   # REQUIRED under "effective"
par_shift_bp = 10.0
```

`statistic = "effective"` **without** the `stochastic.effective` block is rejected at
config load, not warned. That block's shift size defines the comparison; without it
the tilt would compare an effective asset duration against a Macaulay liability one,
which is worse than either consistent pair.

**Why you might want it.** Macaulay duration is an average time to payment. It cannot
see whether the cash flows themselves move when rates do — and for a UL liability they
move a great deal. The key-rate decomposition measures a representative block's
short-end sensitivity at **−4.45 years**: the crediting response, which raises the
liability PV as rates rise, opposite in sign to discounting and larger than it. A
Macaulay pair is blind to that channel entirely, so the tilt is driven by a number
that omits the largest part of what it is hedging.

**The pairing is deliberately asymmetric.** A bond's cash flows are fixed, so its
effective duration *is* its modified duration. A liability's are not. Comparing them
is comparing the liability's **total** rate sensitivity against the assets' **pure
discount** sensitivity — which is the gap a hedge exists to close. Macaulay-to-Macaulay
looks more symmetric and measures less.

**It will change the tilt.** On a two-bond portfolio at a flat 4%:

| measure | asset duration |
|---|---|
| Macaulay | 6.679703 |
| effective | 6.422883 |

The asset side alone differs by **3.84%**, which is `y/(1+y)` to within a hundredth —
exactly what fixed cash flows predict. With a liability duration between the two and a
tight band, the same portfolio tilts **shorten** under Macaulay (gap −0.128) and
**lengthen** under effective (gap +0.128): opposite directions from one portfolio and
one liability. Expect the liability-side difference to be larger still.

**Cost.** Negligible. Holdings revalue, they do not re-project: each leg is the
existing valuation with the discount spread adjusted by `±Δy`, which is arithmetically
identical to shifting every curve tenor because a holding discounts at
`curve.rate_at(remaining) + spread`.

**MBS keep their approximation.** The WAL/2 Macaulay stand-in is unchanged, and their
effective duration comes from the same rate shift — so with no prepayment response in
the model, it is their modified duration. Documented, not fixed.

**Default is byte-identical.** Absent or `macaulay`, nothing changes: no extra
valuations, no write-back change, and the golden digest is unmoved. That is by design,
not by luck — the switch defaults to the pre-feature pair.

### Asset key-rate vector (asset-key-rate-duration)

The asset portfolio also carries a **key-rate duration vector** — one sensitivity per
node of its discount curve, `(Σ MV(k−Δy) − Σ MV(k+Δy)) / (2·Δy·Σ MV(0))`, computed by
revaluation rather than projection.

There is no config key of its own. With both the `effective` and `key_rate` liability
blocks on, the `DurationGapsResolved` event pairs the two vectors into a **per-tenor
hedge gap** — `liability − asset` at each shared tenor — which is the thing that says
*which part of the curve is unhedged*. Worked example:

```
hedge_gap=[12mo=0.061  60mo=2.272  120mo=-5.540  360mo=0]
unmatched_tenors=[3mo 24mo]
```

Positive means the liability is longer than the assets at that tenor (under-hedged
there); negative means the reverse. Here the assets run 5.5 years long at ten years —
a ten-year bond — while the liability runs 2.3 years long at five.

**`unmatched_tenors` is not a footnote.** The liability vector's tenors come from the
*scenario* curve and the asset vector's from the *portfolio discount* curve, and those
can differ. In the example the scenario carries `[3, 12, 24, 60, 120, 360]` and the
portfolio `[12, 60, 120, 360]` — so 3mo appears on the liability side only, and 3mo is
where the crediting response sits. Intersecting the two silently would drop the
largest entry in the liability vector and show a tidy-looking profile with no
indication anything was missing.

**Its shape differs from the liability vector's, and the difference is first order.**
Both are zero at the shocked node's neighbours, full at the node, and plateau past the
ends. But between neighbours:

| | interpolates | shape |
|---|---|---|
| liability | par rates, linearly | symmetric tent |
| asset | discount factors, log-linearly | tent **scaled by `t_node / t`** |

Because `ln(DF(t)) ∝ t·ln(1+r)`, the share arriving at tenor `t` picks up a `t_node/t`
factor — amplified below the shocked node, damped above. Measured at a 60-month shock:
**0.62 at 24mo and 0.83 at 36mo** going down, **0.67 at 72mo and 0.33 at 90mo** going
up. A symmetric tent would give 0.25, 0.50, 0.80, 0.50.

So **the asset vector carries more of its sensitivity on the short side of each node
than the liability vector does.** Anyone comparing the two bucket by bucket should know
that before attributing the difference to the portfolio.

**NAER check covers the default ladder only.** The R3 NAER consistency check
(below) compares class charges against the **default** ladder's mix. A run
living mostly in rule or duration ladders can drift from the NAER-checked
default mix; extending the check across rule ladders is a deliberate
follow-on. The dynamic layer chooses *which* ladder buys — it never alters the
AG 53 charge algebra or purchase pricing, so PHNY, splicing, and structures
operate on the effective ladder unchanged.

## NAER consistency check (R3)

The reserve-side NAER proxy (`NaerConfig.default_charge` /
`expense_charge`, authored on `[earned_rate]` NAER bundle sections) remains
a **separate input**, but as of R3 the engine reconciles it at run setup:
each NAER basis's charges are compared against the allocation-weighted
class charges of the reinvestment mix
(`Σ w × p_default·(1 − recovery)` / `Σ w × investment_expense`, weights
renormalized over classed buckets). Divergence beyond the tolerance —
default 25 bps, override via `reinvestment.naer_tolerance` — emits a
**warning** (progress line + Warning diagnostic on the single-projection
path; the sweep checks the outer-loop spec with progress warnings). The
check never errors and never alters results: the two assumptions are
legitimately separate; the warning exists to kill silent drift (decisions
`impl-reinvclasses-004`, `impl-reinvyields-003`).

## R2 limitations (deliberate stage boundaries)

- **No cash-flow haircut for default cost.** Charges net the earned rate
  only; coupon/principal cash flows are unhaircut until R4's amortizing
  structures bring CDR/LGD mechanics (decision `impl-reinvclasses-001`).
  v1 liquidity is slightly optimistic — documented, not silent.
- **PHNY setup-time limitation — resolved in R3.** Purchases are re-tested
  at their spliced values; see "Purchase-time PHNY" above.
- **Class purchases are bullet bonds** (floating/amortizing/PIK = R4);
  `liquidity_tier` is recorded but not yet enforced (BMA constraint = R5).
