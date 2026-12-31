# Audit-workbook golden run

The MVP tie-out golden: a single vanilla UL policy under `ul_standard`, with
decrements zeroed so inforce ≡ 1.0 (pool == per-contract exactly — see
`alignment.go`).

## Artifacts
- `data/contracts/golden_audit_nb.csv` — one policy: M / NS / issue age 45 / $250k face.
- `data/sample_runs/golden_audit_run.json` — run config: product `ul_standard`,
  240 months, `credited_rate_override = 4.5`, `mortality_multiplier = 0.0`,
  `lapse_scale = 0.0`, `premium_factor = 0.0144` (≈ $3,600/yr),
  `audit.sample_rate = 1.0`, `audit.capture_calculation_trace = true`,
  `tracestore.write_monthly_periods = true`, `tracestore.write_calculation_trace = true`.

## Run command
```
set -a && . ./.env && set +a
./target/release/rips-engine run --config data/sample_runs/golden_audit_run.json \
    --data-dir data --output-dir output
```

## ClickHouse persistence (verified 2026-07-10)
The former streaming-drain blocker was fixed engine-side by PR #150
(`feat/alm-time-zero-inception`); see git history of this file. Current golden
facts are from run `f79074cc-dcad-4a11-872a-65b42e96a10a` on the corrected
premium engine (`fix/premium-issue-collection`, PR #175):

- `policy_monthly_period`: 240 rows, months **1..240** (1-based, per the table
  contract).
- `policy_calculation_trace`: 8,880 rows, months 1..240. NAR present exactly
  where T-012 expects it: `field='net_amount_at_risk'`, `basis='Current'`,
  `phase='CalcNaar'`, 240 rows.

Premium convention (actuary design ruling, PR #175): premium is collected on
policy issue and each monthiversary — month m's ApplyPremium is the
monthiversary m−1 collection, so a 240-month run has exactly 240 collections.
New business opens at **zero AV** (`InitialAV = 0`); the old
one-modal-premium `with_details` seed was a first-premium double count and is
gone. `cumulative_premiums(240)` = 72,000 = total money in.

Spot facts the registry/tests are pinned against (run `f79074cc`):
- **Premium is monthly**: `premium = 300.00` every month
  (`default_premium_mode = 12`, AnnualPremium 3,600 / 12).
- Month-1 walk: 0 (BOM) + 300 (premium) − 222.50 (expenses: 15 load +
  120 annual fee + 87.50 unit load) = 77.50; − 7.8898 COI
  (NAR 249,106.7357 × compound monthly rate from annual 0.38/1000) + 0.2558
  interest ((1.045)^(1/12)−1 on post-COI AV) = 69.8661 EOM. Guaranteed-rate
  monthly discount in NAR = (1.04)^(1/12).
- EOM(12) = 2,205.4193; EOM(240) = 67,313.6046.
- Annual `policy_fee` fires at months 1, 13, 25, … — 1-based
  `MOD(mo-1,12)=0` timing.

## Golden solve run (workbook-solve-for T-112)

Same policy and assumption levers as the audit golden, but with
`premium_factor = 0.0` (zero stated premium) and
`projection-assumptions/solve_endowment.toml` (`premium_strategy =
solve_to_maturity`), so the T-110 setup-time pre-solve fires and the policy
marches at the solved premium.

- `data/sample_runs/golden_solve_run.json` — run config.
- **Solved endowment premium: `3,728.33`** — smallest level annual premium
  with CV ≥ corridor-adjusted DB at maturity age 121 (solve horizon
  912 months = (121 − 45) × 12; the run's 240-month reporting horizon does
  not cap the solve). Bisection to $0.01 within the §7702 bracket,
  `achieved_endowment = true`.
- Stability: byte-identical across two live runs
  (`56f95111-5101-4934-a01f-339ea6a7e66d`, `36e238a0-a0eb-484d-9159-f331c7664158`,
  2026-07-13) and across trace-capture on/off (pinned by
  `engine_endowment_presolve_byte_identity` in `tests/engine_integration.rs`).
- `policy_calculation_trace`: exactly one row per policy —
  `field='solved_endowment_premium'`, `basis='Current'`,
  `phase='Assumption'`, `month=1`, `value=3728.33`.
- Run manifest: `solved_endowment_premiums = {"1": 3728.33}`.
- Marched premium = 3,728.33 / 12 = 310.6942/month (pinned by
  `engine_endowment_presolve_gates`).
- Plausibility: 3.6% above the audit golden's $3,600 illustrated premium —
  same order of magnitude, endowing at 121 on the Current basis (4.5%
  credited). Actuary hand-check per T-112.

### Solve workbook facts (verified through LibreOffice recalc; residual
### RE-DEFINED 2026-07-15 — endow for the SPECIFIED AMOUNT, actuary ruling)

**Endowment target (actuary ruling, 2026-07-15):** the maturity solve
endows FOR THE SPECIFIED AMOUNT — residual = CSV(T) − SpecifiedAmount.
Targeting the DB (the pre-ruling residual CSV − DB) is circular under
Option B (DB = specified amount + AV) and corridor-degenerate under
Option A at omega ages. The solved premium is UNCHANGED (3,728.33): the
binding boundary is the corridor race either way (below).

- **The solve's true dynamics (corrected 2026-07-15 — the earlier
  "mid-life COI pinch" prose was wrong):** the binding constraint is the
  CORRIDOR RACE at attained ~110. At `P_engine` the AV catches the
  corridor crossover (corridor ≈ 1.00 ⇒ effectively AV ≥ specified
  amount) at attained ~111 — DB rides the AV, NAR → 0, COI → 0, and the
  fund coasts at 4.5% to **AV(912) = 418,404.81**. At `P_engine − $0.01`
  the AV arrives at attained ~110 just short of crossover, DB stays
  250k, and omega-age COI (11.9k/MONTH at 114) collapses the fund —
  first negative month 842, −13.4M by 912. The premium→terminal-AV map
  is DISCONTINUOUS at the boundary (lapsed → ≈418k, nothing between), so
  "CSV(912) = specified amount exactly" is infeasible for a level
  premium on this product.
- **`MinEomAV` at `P_engine`: +80.0632 — at MONTH 1** (first-month fee +
  unit load), not mid-life.
- **Residual at `P_engine`: +168,404.81** (= CSV(912) 418,404.81 −
  specified amount 250,000).
- **Minimality (REQ-112)**: at `P_engine − $0.01` the effective residual
  is **−250,000** (early lapse, `−SpecifiedAmount` per the engine rule) —
  proven via a second LibreOffice recalc pass.
- **Bind-guard: 387 flips** of 912 months — the maturity-horizon
  projection is NOT affine in premium; the closed-form `P*` self-flags.
  The engine value / Go re-solve are authoritative.
- **Precision ruling (actuary, 2026-07-15; refined same day):** near the
  corridor-race bifurcation the boundary premium is sensitive out to
  ~16-17 decimal places (machine precision — the residual flips on
  last-ulp differences). Carrying the full float64 is REQUIRED, not
  merely tolerated. The GMP is a purely notional number that lives only
  inside the statutory valuation environment (never billed, never
  leaves valuation) — which is exactly why no billing grid ever forces
  it onto pennies — and its one real consumer is precision-CRITICAL: a
  GMF reprojection fed a GMP that is off in its last digits diverges at
  late durations (the bifurcation compounds), the blown-up GMF craters
  r = fund/GMF, and the reserve is artificially understated — an
  anti-conservative, regulatory-direction error. Scope of the existing
  tolerances: the penny-snap bisection belongs to the ILLUSTRATED /
  billable maturity-premium solve; the bracket-width convergence and
  the DEC-105 ±$0.02 gate tolerance govern the workbook COMPARISON, not
  the value itself. A valuation-grade GMP variant (the same solve under
  GUARANTEED assumptions) must skip the penny snap and carry the raw
  bisection value at full f64 end-to-end.
- **Go re-solve (`RunGate` solve phase): 3,728.33 — the engine premium
  exactly, |Δ| = 0.0000** (~25 residual evaluations); its residual
  re-verified through a third LibreOffice pass. Gate ≈ 11 s.
- **Twin column set**: the Solve-Projection sheet carries a second full
  column set at SolvePremium + $1,000 (closed-form/bind-guard
  apparatus) whose terminal AV is 1,858,030 — banners over both sets now
  mark PRIMARY vs TWIN so the twin is not misread as the solve result.

## Golden reserve run (workbook-reserve-validation T-212)

> **recipe-path-gpvad PR-3 (2026-09-10):** the `vm20_sr` basis now reserves on the
> block-level VM-20 scenario reserve (starting assets + greatest present value of
> accumulated deficiency on the block's aggregate cash flow, CTE(70)) by default. On
> this mortality-free golden the policy's flows are pure premium inflow, so the SR is
> **0** through month 24 (35,239.30 at month 240) where the old per-scenario floored
> NSL was 4,263.65 at month 24; `vm20_reported` is unchanged (the DR dominates the
> max). The VM20 sheet reads the `scenario_{i}_reserve` / `block_*` rows when present
> and the per-scenario NSLs on an opted-out run (`inner_loop.gpvad.enabled = false`).
> The month-24 SR pins below describe the opted-out (per-policy NSL) mode.

Product **`ul_reserve_demo`** — a mechanics clone of `ul_standard` (pinned
by `reserve_demo_product_is_a_mechanics_clone_of_ul_standard`) carrying the
reserve-validation valuation bases, on a dedicated product because every
declared method-bearing basis is eagerly resolved/computed by batch
consumers and the vm20 recipes need run-wired dispatch context.

- `data/sample_runs/golden_reserve_run.json` — golden policy shape
  (`contracts/golden_reserve_nb.csv`: explicit annual premium 3,600,
  product-default monthly mode), 240 months, inner-loop bases firing
  MONTHLY: `statutory` (= `ul_crvm_basic`), `statutory_no_deficiency`
  (= `ul_crvm_no_deficiency`), `vm20_dr`, `vm20_sr`, `vm20_reported`;
  `airg_2017_baseline` = the 16-scenario CIR test set
  (`scenarios/cir_test_set.toml`). The vm20 bundle's `lapse.base`
  retargeted to the registered `lapse_base` table; the NPR prescribed
  basis name `vm20_npr_2017_cso` maps to the vm20 statutory bundle
  (2024 CSO stand-in data under the regulatory 2017 CSO name — swap when
  2017 CSO tables land).
- Outer AV path identical to the audit golden (CSV(240) = 67,313.6046).
- **Stability**: breakdown rows identical across runs (`e85222fb`,
  `65bfad4f`, full-outer-join diff = 0 rows). **Byte-identity (REQ-241)**:
  pre-existing components identical pre/post emission (baseline
  `90299078` vs `5bbd6a75`, 0 mismatches). Final pinned run: `d4aac0f6`.

### Pinned facts (per-contract; DEC-205 demonstration month = 24)

At-issue Alpha/Beta solve (statutory basis = alt-min-free values too —
same bundle): **Alpha 1,070.3622, Beta 292.6339, E 1,863.6190**
(firing-invariant, identical every month).

| component (m24) | statutory (`ul_crvm_basic`) | statutory_no_deficiency |
|---|---|---|
| prospective_reserve | 3,850.4959 | 3,850.4959 |
| adequacy_ratio (r) | 0.0924 | 1.0 |
| guaranteed_maturity_fund | 50,169.1021 | — (Unity) |
| crvm_reserve | 355.6919 | 3,850.4959 |
| floor_1 (CSV) | 4,263.6497 | 4,263.6497 |
| floor_2 (tabular 1/24) | 2.5989 | — (no tabular floor) |
| nsl | 4,263.6497 (CSV binds) | 4,263.6497 (CSV binds) |

- `deficiency_addition` = 0 at every month on the golden (rows omitted).
- **CSV floor lookup (T-223 finding)**: the floor does NOT reuse the
  projection's BOM-AV surrender-charge column — dispatch builds its own
  lookup (dispatch.rs @758): `policy_year = ⌊v/12⌋+1` applied to the EOM
  AV at the valuation month. Workbook floor formula
  `INDEX(eom_av, ValuationMonth)×(1−VLOOKUP(INT(ValuationMonth/12)+1,
  SC_Sched,2,FALSE))`; the wrong (projection-SC) transcription misses the
  golden floor by $26.83.
- r-ratio path: 0.0015 (m1) → 0.0924 (m24) → 0.7229 (m120) → 1.0 (m240);
  statutory NSL m1 = 62.8794 (CSV) vs no-deficiency m1 = 2,853.8094
  (prospective binds above CSV at issue under Unity).
- VM-20 (m24 / m120), **current pins (post CFM-fix + §9 lapse-margin
  prebake)**: DR prospective (CFM at NAER 0.0425) **−12,127.0086 /
  +2,612.5767**. Pin history: −6,900.1535 / +4,621.7502 before the CFM
  double-offset fix (the bug dropped the first v months of flows on
  AtValuation paths); −10,467.1811 / +2,899.4689 after the CFM fix but
  before the §9 lapse-margin prebake (the ×0.85 margin on
  [behavior.lapse.base] was silently unapplied — now PREBAKED into the
  resolved LapseTable on every path). NPR (floor_2) 2,130.6941 /
  21,410.4179 (unchanged — Alpha/Beta solve, no lapse);
  `reported_npr` / `reported_dr` / `reported_sr` rows land on
  `vm20_reported` and `selected = max` verifies (4,263.6497 / 28,616.298 —
  unchanged, the CSV floor binds). SR == DR at the pinned months (the CSV
  floor dominates every scenario, so the CTE(70) collapses to the common
  floored value — the workbook's CTE calculator demo still verifies the
  aggregation arithmetic). T-233 emission adds `scenario_{i}_nsl` (16
  rows) + `cte_level` 0.7 + `cte_worst_n_count` 5 on the vm20_sr/reported
  bases. Re-pinned on run `845cf73b`.
- Actuary plausibility check requested per T-212 (r-ratio path, Beta vs
  gross 3,600 — no deficiency, DR sign pattern at NAER 4.25%).

### ul-model-reg-gmf basis `statutory_model_reg` (PR-2, T-323/T-324, 2026-07-16)

The literal Model Reg 585 construct (`ul_crvm_model_reg`) added to both
golden runs as its own basis. Standard golden runs `b79ac895` /
`c3d20a8b` (byte-identical, 0-row full-outer-join diff); **REQ-340**: all
pre-existing bases byte-identical to pinned run `845cf73b` (21,690 rows
each side, 0 mismatches). Deficient golden `d6c89420` — pre-existing
bases byte-identical to `a80c749f`.

- **GMP (raw f64, never rounded): modal 381.7995811724965 / annualized
  4,581.594974069958** — identical at every firing month AND across the
  standard (3,600/yr) and deficient (3,300/yr) goldens: the GMP is a
  product/issue-age property, independent of policy state (DEC-303's
  point, demonstrated).
- **Alpha 1,070.3622 / Beta 292.6339 / E 1,863.6190 — identical to
  `ul_crvm_basic`** on both goldens: the GMP-funded at-issue path
  (DEC-304) shifts Alpha/Beta only through corridor-driven DB effects,
  and the corridor never binds on these goldens. Prospective identical
  per month too.
- **r-ratio path (the construct's payoff)**: 0.8597 (m1) → 0.9464 (m24)
  → 0.8996 (m120) → 0.8981 (m240) — a stable funding-adequacy measure
  (3,600/yr actual vs 4,581.59/yr GMP), vs the old terminal-read path
  0.0015 → 0.0924 → 0.7229 → 1.0. GMF(v) pins: 81.26739307715336 (m1),
  4,896.866280427121 (m24), 31,808.25660573472 (m120), 74,953.7391636393
  (m240).
- **Reported NSL unchanged at every pinned month on BOTH goldens**
  (m24 4,263.6497 / m120 28,616.2980 / m240 67,313.6046; deficient m24
  3,714.1969): the model-reg crvm is much larger than the old construct's
  (m24: 3,644.12 vs 355.69) but the CSV floor still governs these
  goldens. The construct changes the r-ratio story, not the reported
  reserve, on this policy shape.
- **T-324 — deficiency under the GMP gate**: on the deficient golden the
  gate is CLOSED (GMP 381.80/mo ≥ Beta 292.63/mo) — `deficiency_addition`
  row absent on `statutory_model_reg` while the actual-gross basis keeps
  the pinned 255.3680. Under the literal Model Reg rule, an underpaying
  POLICYHOLDER does not create a deficiency; only aggressive PRODUCT
  guarantees (GMP < Beta — e.g. guaranteed COI well below valuation
  mortality, the XXX/AXXX X-factor territory) can. A Model-Reg-deficient
  demo therefore needs a different PRODUCT, not a different premium —
  open actuary decision (kept with the workbook leg).
- Cache (T-320): monthly firings reuse the cached GMP + GMF track
  (standard golden run wall time ~73 s with the added basis, in line
  with the 5-basis baseline).

### Model Reg workbook leg (PR-3, T-330..T-332, verified through LibreOffice recalc 2026-07-16)

Three additions to the reserve workbook, all tied out first-run — the
first workbook leg that found NO engine defect:

- **GMP-Projection** — the GMP-funded at-issue track as live formulas to
  maturity (opens at ZERO AV per the #175 in-cycle convention; premium =
  GmpModal via the GmpAnnualized rename; the ×mode/÷mode round-trip's
  possible last-ulp wobble is dominated by the engine's ~1e-12-relative
  bracket). Scalars: **GMF(v)** = INDEX at the ValuationMonth (the
  at-the-month read, NOT the terminal LOOKUP), and the **GMP solve
  residual** (CSV(T) − SpecifiedAmount with the never-negative guard).
- **GMP-Commutation** — the DEC-304 stack: statutory mortality/discount,
  DB from the GMP-FUNDED track. Proves Alpha/Beta/E equal the basic
  stack live (corridor never binds) instead of assuming it — a corridor
  bind on the GMP fund would flow into this sheet automatically.
- **Reserve sheet rows 29–44** — the Model Reg chain beside (not
  replacing) the ul_crvm_basic demonstration: GMF(v), r = min(1,
  fund/GMF(v)) with NO GMF ≤ 0 → 1 arm, prospective from the GMP stack,
  the DEC-303 GMP gate rendered LIVE but CLOSED (DEC-305) with the
  fail-loud shape — if the gate ever opens, the row yields #N/A, the
  ISERROR-propagating ModelRegGate FAILs, and the artifact cannot ship
  until the alt-min model-reg chain is transcribed.

Gate facts (standard golden b79ac895, demonstration month 24):

- **GMP residual at the engine value: +6.6502** — under GUARANTEES the
  track endows for 250,006.65 at 121: no corridor-race overshoot (the
  +168k pathology is a CURRENT-basis artifact of the illustrated solve).
- **Minimality: −250,000.0000 at GMP − $0.01** — one penny below, the
  track dips negative (the never-negative guard binds, not the maturity
  shortfall) and the effective residual collapses to −SpecifiedAmount.
  The f64-scale bifurcation, demonstrated through independent recalc.
- **NoSnap re-solve: 381.7995811725, rel Δ = 0.00e+00** — bit-exact.
  Honest caveat: partly structural (Hi = 2×engine makes the engine value
  the FIRST bisection midpoint, and every lower midpoint fails), so the
  load-bearing verification is the residual + minimality pair, not the
  re-solve equality alone.
- Deficient golden d6c89420: Model Reg section ties with r 0.8244 and
  deficiency 0 (gate closed — state-independent) while the ul_crvm_basic
  rows tie their 255.3680; both gates PASS in one artifact.
- Gate wall time ≈ 21 s (one extra LibreOffice pass for the GMP
  minimality check).

## ULSG firing-gate golden (xxx-axxx PR-2, T-420/T-421, 2026-07-22)

The DEC-305 carry, landed: the Model Reg deficiency gate FIRED by
PRODUCT design. New product `ulsg_reserve_demo` (gul_lifetime's NLG
shape; guaranteed COI = the 0.50× `coi_ulsg_guar` manual; guaranteed
rate 4%), one contract — 45 / M / NS / $250k / 4,800/yr monthly, new
business 2025-01-01.

- `data/contracts/ulsg_reserve_nb.csv` + `data/sample_runs/golden_ulsg_run.json`
  (240 months, monthly inner loop, bases `statutory` = `ag38_section_8d_shadow_fund`
  and `statutory_model_reg` = `ag38_section_8d_model_reg`, decrements
  zeroed, `audit.sample_rate = 1.0`).
- **Stability**: runs `9a168e80` / `214f2919` / `3be088f9` byte-identical
  (full-outer-join diff = 0 rows). **Pinned run: `3be088f9`** (the
  post-migration-15 run with complete tracestore data — see ops note).

### The gate story (the point of the feature)

- **GMP (raw f64): modal 264.01511137123634 / annualized
  3,168.181336454836** — below the valuation net premium. **Gate:
  264.0151/mo < Beta 292.6339/mo → FIRES**, while the same contract's
  actual gross (400/mo) sits ABOVE Beta so the `statutory` basis's
  actual-gross gate stays CLOSED (zero `deficiency_addition` rows on
  `statutory`). Deficiency as a product/issue-age property — DEC-303's
  point, now demonstrated in the affirmative on one contract.
- **GMP_alt ≡ GMP** (bit-identical): the GMP solve depends only on the
  product's guaranteed mechanics (table COI, guaranteed rate, loads),
  which are valuation-basis-independent — the alt-min chain differs in
  the COMMUTATION (alt prospective 4,937.2056 vs basic 3,850.4959 at
  m24), not the funding track. Expected shape for any table-COI
  product; a product whose COI falls back to mortality-derived rates
  would split them.
- **Alpha 1,070.3622 / Beta 292.6339 / E 1,863.6190 — identical to the
  ul_standard-family goldens**: same statutory bundle, same
  face/age/mode, and the corridor never binds the GMP-funded track, so
  the Alpha/Beta stack is unchanged across products. A free
  cross-product consistency check.
- **Deficiency profile**: addition fires at months 1..225
  (`deficiency_addition` rows; m0 has both reserves 0), then the
  alt-min chain crosses BELOW basic at late durations (m240: alt
  51,870.11 < basic 52,325.38 ⇒ addition 0) — the 1.50× uplift @ 3.5%
  proxy conserves early and converges late, as expected.

### Pinned facts (per-contract; demonstration month 24, run `3be088f9`)

| component (m24) | statutory (`ag38_section_8d_shadow_fund`) | statutory_model_reg (`ag38_section_8d_model_reg`) |
|---|---|---|
| GMF denominator | 155,976.5635 (terminal read, reprojected) | **4,232.8054** (GMF(24), GMP track) |
| adequacy r | 0.05226604837 | 1.0 |
| prospective | 3,850.4959 | 3,850.4959 |
| crvm | 201.2502 | 3,850.4959 |
| alt-min crvm | — (no alt rows: actual-gross gate) | **4,937.2056** (r_alt = 1) |
| deficiency_addition | (absent — gate closed) | **1,086.7097** = max(0, alt − basic) |
| floors 0..3 | 0 / 7,826.1875 / 2.5989 / 4,851.1982 | identical |
| NSL | 7,826.1875 | 7,826.1875 |

- **Floor narrative**: the §8D `ShadowAccountFunded` floor (month-1
  hybrid pool EOM AV = 4,851.198191879755, month-constant by the
  Phase-8 read) BINDS at months 0–15; the CSV floor takes over from
  month 16. Honest caveat: the reported NSL is floor-governed at every
  month on this contract — the fired gate changes the SUBTOTAL story
  (crvm + 1,086.71), which is what the workbook chain ties; it does
  not move the reported reserve (same situation as the ul_crvm
  goldens). A demo where the addition surfaces in NSL would need a
  contract shape whose CSV floor sits below crvm + addition — actuary
  call, not taken here.
- `statutory`'s r = 0.0523 at m24 is the old terminal-read construct
  doing what it does on a well-funded aggressive product (fund 8,152 vs
  a 155,977 terminal denominator) — kept as the side-by-side contrast;
  its NSL is floor-governed identically.

### Byte-identity (REQ-422/470, verified 2026-07-22)

Both pre-existing goldens re-run on the PR-1 engine and full-outer-join
bit-compared against their pins:

- Standard golden `4994edc2` vs pinned `b79ac895`: **0 value mismatches
  on every basis**; `statutory_model_reg` gains exactly **+1,446 rows**
  (6 `alt_min_*` components × 241 firings) — the documented REQ-422
  re-pin (the closed gate now carries its alt-min chain, so one live
  deficiency formula serves closed and fired states in PR-3). No rows
  lost anywhere.
- Deficient golden `9d2cc468` vs pinned `d6c89420`: same shape — 0
  mismatches, +1,446 alt rows on `statutory_model_reg` only. The
  actual-gross basis's pinned 255.3680 addition unchanged and carries
  NO alt rows (the fields are Gmp-gate-gated, REQ-420).
- **New pinned runs: standard `4994edc2`, deficient `9d2cc468`** (the
  prior pins remain in ClickHouse for lineage).
- Ops note: the first runs surfaced a live-ClickHouse schema drift —
  migration 15 (`block_liability_monthly.net_spread`) was in-repo but
  never applied, so every tracestore-on run since the net-spread
  feature had been dropping its `block_liability_monthly` rows
  (non-fatal warnings). Migration 15 applied 2026-07-22 (verified via
  system.columns); the pinned ULSG run `3be088f9` is post-fix and
  carries the complete 241-row block-liability set. Reserve tables
  were never affected.

### xxx-axxx workbook leg (PR-3, T-430..T-432 — build-time; recalc gate lands in PR-4)

The DEC-305 trap retires: the Reserve sheet's Model Reg deficiency row is
now the LIVE two-sided formula
`=IF(GmpAnnualized/12>=GmpBetaClosed,0,MAX(0,AltMinGmpCrvm-ModelRegCrvm))`
— verified in BOTH states in one suite (the closed goldens tie 0; the
ULSG firing golden ties the pinned 1,086.7097). Structural additions:

- **AltMinGMP-Projection / AltMinGMP-Commutation** — the REQ-304 alt-min
  recursion rendered live: its own blue GMP input (`AltMinGmpModal`,
  seeded from the `alt_min_gmp_modal` emission), its own GMP-funded
  track, and its commutation stack on the alt-min mortality/discount.
  The Reserve sheet's Model Reg block gains the full alt chain
  (GMF_alt(v), r_alt, alt prospective, alt CRVM = the `alt` side of the
  addition), each tied to its REQ-420 emitted component.
- **§8D shadow floors** — both chains render Floor 3 (ShadowAccountFunded)
  when their recipe carries it: the AtEvent{month 1} pool EOM AV
  (per-contract EOM(1) × l[1]), MONTH-CONSTANT by the Phase-8 read,
  transcribed as such. Binds months 0–15 on the ULSG golden.
- **GuarCOI_Table** — every guaranteed-basis track (Guar-Projection, the
  GMP tracks, GMF-Projection) now prices COI from the product's
  basis="Guaranteed" mapping (the ULSG demo's 0.50× `coi_ulsg_guar`
  manual); products without a split resolve to the shared manual, so the
  pre-xxx-axxx goldens are numerically unchanged.
- **Loader relaxation** — `LoadModelRegInputs` accepts any recipe with a
  UNIQUE gmp_solve-funded path (the two-path `ag38_section_8d_model_reg`
  shape; 0 or >1 rejected), captures the shadow-floor path, checks the
  model-reg and statutory methods share one alt-min binding, and reports
  the gate state (`GateFired`).
- The Reserve sheet layout is now laid sequentially (the shadow floor and
  alt chain extend it); every cross-referenced cell travels by defined
  name, and the PR-4 gate already resolves through defined names only.

### xxx-axxx gate facts (PR-4, T-440/T-441 — verified through LibreOffice recalc 2026-07-22)

The fired Model Reg gate is now a VERIFIED state (run `3be088f9`,
demonstration month 24):

- **FIRED deficiency tie: live 1,086.7097 vs engine 1,086.7097** through
  the independent LibreOffice recalc — and the recalced arithmetic
  decomposes as alt CRVM 4,937.2056 − basic CRVM 3,850.4959. The live
  two-sided formula serves both states: the closed goldens keep tying 0.
- **Alt-GMP triple (fired legs only)**: residual **+0.0005** at the
  engine's alt GMP 264.0151113712 (the alt track endows for
  250,000.0005 at 121); minimality **−51,583.93** at −$0.01 (a penny
  below, the maturity shortfall is ~$51.6k — the f64 knife edge in the
  endowment race); NoSnap re-solve **264.0151113712, rel Δ = 0.00e+00**
  — bit-exact. The Layer-1a alt residual runs FREE on every Model Reg
  workbook (closed goldens included); the expensive legs
  (minimality recalc + re-solve) run on fired gates.
- **Gate wall time ≈ 29 s** on the fired golden (one extra LibreOffice
  pass for the alt minimality, on top of the GMP pair) — T-441 record.
- **Sabotage**: `AltMinGmpModal` perturbed +$5 FAILs by name
  (`alt-gmp minimality`, `alt-gmp re-solve`).
- **Construct finding (the workbook streak continues, engine unharmed)**:
  scanning the new AltMinGMP sheets exposed `#DIV/0!` in every
  commutation tail past survivorship extinction — the alt-min ×1.50
  uplift clamps q = 1 near omega, l hits literal 0, and `Ax = Σ/l` is
  undefined. All commutation sheets now blank those rows
  (`IF(l=0,"",…)`); the valuation-month INDEX reads never touch them.
  The pre-existing `AltMin-Commutation` twin carried the same latent
  tail — it was simply never in the error scan.
- gate.go's DEC-305 trap message retires: a fired gate is a verified
  state; an UNTIED row (fired or closed) is the failure.

## Regulation XXX segmented-deficiency golden (xxx-axxx PR-8, T-483, 2026-07-23)

The Model 830 per-segment deficiency on the ULSG demo product: basis
`xxx_statutory` (= `xxx_segmented_deficiency`), one contract —
45 / M / NS / $250k / 3,600/yr monthly, issue 2025-01-01 (the
projection-date era resolution reaches the 2001-CSO vintage — see the
ALM limitation below).

- `data/contracts/xxx_reserve_nb.csv` + `data/sample_runs/golden_xxx_run.json`
  (240 months, monthly inner loop, decrements zeroed, audit 1.0).
- **Stability**: runs `8436b85a` / `f308aa3e` byte-identical
  (full-outer-join diff = 0 rows). **Pinned run: `8436b85a`.**

### Pinned facts (per-contract, demonstration month 24)

The classic XXX shape — a LEVEL gross premium covers the early
segments' valuation net premiums but not the ultimate segment's:

| segment (manual [13, 121, 241]) | deficiency beta /mo | deficient (gate 300/mo) | PV shortfall |
|---|---|---|---|
| 0 — months 1–12 (< 13 ⇒ degenerate zero solve) | 0.0 | no | 0 |
| 1 — months 13–120 | 30.53548044036725 | no | 0 |
| 2 — months 121–240 | 177.4202004850577 | no | 0 |
| 3 — months 241–maturity | 931.5840775933449 | **YES** | **45,648.95672448419** |

- **deficiency_addition = 45,648.9567 = segment 3's shortfall alone**
  (the per-segment sum ties by construction and by pin).
- crvm 67,400.7491 (adequacy 1.0 via the unitary/segmented selector);
  subtotal = NSL = **113,049.7058** (no floor binds; floors: 0 /
  CSV 5,484.5379 / tabular 2.5989 / unitary 0).
- Deficiency basis: the 2001-CSO era vintage of `ulsg_xxx_deficiency`
  (2024 CSO × 1.20 + the X-factor vector 0.35→1.00 over years 1..14 —
  ACTUARY-TUNED demo values, sign-off register items 1/3/4/6).
- Basic-side quirks, documented not changed (the Phase-8 first-segment
  convention, spec §2): the emitted whole-contract `alpha`/`beta` are
  segment 1's DEGENERATE ZEROS (the [13,…] boundary makes segment 1
  exactly 12 months), so the prospective is PV(DB)-only. The demo's
  reserve story is the per-segment DEFICIENCY decomposition, which uses
  the correct per-segment betas.

### The X-factor findings (T-482, recorded for the DEC-405 sign-off)

1. **Full-horizon X is monotone as Model 830 intends**: a uniform
   X = 0.5 over every duration strictly DECREASES the addition.
2. **Partial vectors INVERT**: the demo vector (years 1..14, reverting
   to 1.0 after — the ruled tail semantics) yields a LARGER addition
   than no X at all — suppressed early mortality raises survivorship
   INTO the uncovered late segments whose shortfalls dominate the PV.
   **The vector's coverage horizon is a real actuarial choice, not a
   formality.** Pinned by `xxx_segmented_deficiency_end_to_end`.

### Era routing + the ALM limitation

`ulsg_xxx_deficiency` is ONE bundle_id with two vintages (1980-CSO era
through 2003-12-31 — ×1.50, no X; 2001-CSO era from 2004-01-01 — ×1.20
+ X vector). `resolve_basis(set, _, issue_date)` IS the era router
(verified: 2000 → 1980-era, 2010 → 2001-era, 1970 → clean failure).
**Limitation (flagged follow-up)**: the ALM engine path resolves aux
bundles at the RUN's projection_date (alm_setup.rs @876) cached per
(basis, mort_key) — per-policy issue-date era routing is live on the
dispatch/batch paths but a 2025 projection always reaches the 2001-era
vintage through the ALM. Fixing it needs an aux-cache key extension and
an inforce-compat decision (bundles whose effective_start postdates old
issues would stop resolving) — deliberately out of this feature.

### ULSG golden re-pin (additive)

Declaring `xxx_statutory` on `ulsg_reserve_demo` means every ULSG run
computes it (product_config::inner_loop_bases eager computation). The
ULSG firing-gate golden re-pins **3be088f9 → `0f3a02df`**: all prior
bases byte-identical (0 value mismatches), +6,266 `xxx_statutory` rows.

### Reserve workbook facts (PR-2, verified through LibreOffice recalc 2026-07-14)

The 7-sheet reserve workbook (README/Assumptions/Projection/Tie-Out +
Reserve/Commutation/Guar-Projection) transcribes the whole
`ul_crvm_no_deficiency` chain as live formulas; only q_annual, the engine
Alpha/Beta/E references, and CrvmBetaInput are data.

- **At-issue invariant (Layer 1)**: `CrvmInvariantResidual` = **−3e-9**
  after LibreOffice recalc (DEC-206 tol $0.01). The workbook's own
  commutation chain reproduces the engine to floating-point noise: Alpha
  Δ≈8e-12, closed-form Beta Δ≈2e-11, E Δ≈7e-11, month-24 prospective
  Δ≈3e-9 — the guaranteed at-issue path, commutation columns, and
  valuation-premium block are all validated transitively.
- **Layer-2 Beta re-solve (`RunGate` reserve phase)**: bisection on
  `BetaSolveResidual` driving `CrvmBetaInput` over live formulas →
  **292.6400** vs engine 292.6339, **|Δ| = 0.0061 ≤ $0.02** (DEC-206;
  penny-snap limits precision). Engine Beta restored on the artifact.
- Demonstration-month (24) tie-outs all PASS: prospective / adequacy /
  crvm / CSV floor / NSL vs the emitted breakdown components.
- Sabotage: +$5 on `CrvmBetaInput` fails the gate by name
  (`TestReserveGateCatchesPerturbedBeta`).
- Build ≈ 62 ms (NFR-201 ≤ 2 s); gate incl. reserve phase ≈ 8.6 s.

### Reserve workbook facts (PR-3 — production ul_crvm_basic, verified 2026-07-14)

The demonstration basis switched to `statutory` (= `ul_crvm_basic`): two
new sheets (AltMin-Commutation, GMF-Projection) and the full NSL chain on
the Reserve sheet (GMF / r / crvm / alt-min deficiency / three floors).

- **Live GMF ties the engine EXACTLY: 50,169.1021.** The reprojection is
  capped at the ALM's 360-month inner-loop horizon (alm_setup.rs @1299
  `with_max_months(360)` — surfaced as the blue `InnerHorizonMonths`
  input); on the golden the cap binds (survivorship at anchor+360 ≈ 0.51,
  the is_inforce 0.5 break is ~6 years further out). Without the cap the
  transcription missed GMF by ~2× (26,384). Reprojection mechanics: seed =
  outer EOM AV at v, premium = AnnualPremium at the actual mode,
  guaranteed elements, mortality-only decrement (no [lapse] in the
  statutory bundle), pool EOM AV = AV_pc × l[m]/l[v].
- Demonstration-month (24) ties on `statutory`: prospective 3,850.4959,
  r 0.0924, GMF 50,169.1021, crvm 355.6919, floor_2 (tabular 1/24) 2.5989,
  NSL 4,263.6497 — all PASS through LibreOffice; Alpha/Beta/E unchanged.
- **Alt-min twin stack (engine-inert on the golden):** gross 3,600 ≥ Beta
  292.63 ⇒ the deficiency never fires and NO alt-min intermediates are
  emitted — the alt-min chain is verified structurally only (closed-form
  invariant ≈ 0 through recalc; Beta_alt 402.4127 > Beta 292.6339;
  GMF_alt 40,792.6851 from the earlier alt-min survivorship break).
  Alt-min Alpha 903.2197 < basic 1,070.3622 is CORRECT (year-1 offsets
  outweigh ×1.50 on the small base q). Actuary follow-up: a
  deficient-premium golden would exercise the overlay live.
- Alt-min mortality = 2024 CSO × 1.50 with the ENGINE'S lookup clamp to
  [0, 1] (base_table.rs @181); alt-min discount 0.035; tabular factor
  0.04167 — all read from the recipe/bundles, not hardcoded.
- Build ≈ 88 ms; gate incl. reserve phase ≈ 8.8 s.

### Reserve workbook facts (PR-4 — VM-20 leg, verified 2026-07-14)

> **Superseded 2026-09-29** for the DR row: the walk now runs past 0.5
> survivorship and books projected expense. See "VM-20 DR walk re-tied" at the
> end of this file.

Two more sheets on vm20-bearing runs (VM20, NPR-Commutation) + the DR
cash-flow columns on GMF-Projection. All live values tie the engine
EXACTLY through LibreOffice:

- **NPR 2,130.6941** — the prescribed-basis (vm20 bundle: 2024 CSO ×
  0.966, 4.25%) commutation twin with **E = 0** (npr.rs @90); ties the DR
  basis floor_2 at Δ ≈ 1.5e-11.
- **DR −12,127.0086** — the CFM walk on the vm20 reprojection: JOINT
  mortality + lapse decrement with the bundle's [behavior.lapse.base]
  adjustments applied (the §9 ×0.85 margin — PREBAKED into the resolved
  LapseTable since the follow-up fix; the original PR-4 finding was that
  base_rate ignored the adjustments vec and the raw-table DR was
  −10,467.1811), surrender benefits + death claims − premiums at NAER
  0.0425, path breaking at the joint inforce ≤ 0.5 (~anchor+140 months
  under the margined lapse; the 360 cap does not bind here). The CFM
  double-offset engine bug (skip of v entries on AtValuation paths) was
  found by this tie-out and fixed in PR-4.
- **SR (CTE 70) 4,263.6497** over the 16 emitted `scenario_{i}_nsl` blue
  inputs via a LARGE rank helper + AVERAGEIF (non-array); worst-N = 5
  ties `cte_worst_n_count`; scenario 1 rendered live (guaranteed-basis
  walk is scenario-proxy-invariant, so the live chain IS the DR chain).
- **Reported 4,263.6497** = max(NPR, DR, SR) ties `selected`.
- Build ≈ 101 ms; gate incl. reserve + vm20 phases ≈ 10.4 s.
- `scripts/audit_workbook_gate.sh` now runs THREE legs (audit, solve,
  reserve).

## Golden DEFICIENT run (alt-min deficiency demonstration)

Same policy shape as the reserve golden but with gross annual premium
**3,300** (`contracts/golden_deficient_nb.csv`,
`sample_runs/golden_deficient_run.json`) — the level monthly gross
(275) is BELOW the monthly basic Beta (292.6339), so the alt-min
deficiency overlay FIRES. Actuarially the textbook case: the carrier
charges less than the guaranteed-basis valuation net premium while the
policy remains self-sustaining on current assumptions.

TWO ENGINE FIXES were required to make this demonstrable (both found by
the workbook, both value-predicted by the sheet before the fix):

1. **Deficiency-gate units** (dispatch @742): the gate compared the
   ANNUAL gross against the MONTHLY Beta — a ×12 bias that made
   deficiency unreachable for any self-sustaining policy (an annual
   gross below one month's Beta cannot cover the policy fee). Fixed to
   compare LEVEL MONTHLY equivalents (gross_annual/12 vs Beta);
   regression test `deficiency_gate_compares_level_monthly_equivalents`.
   Note Beta drifts WEAKLY with gross (the at-issue construct's opening
   AV = the gross annual premium) — on these goldens the corridor never
   binds so Alpha/Beta/E are identical across 3,300/3,600.
2. **Aux COI table** (alm_setup, both inner-basis loops): the T-5b.3 ALM
   wiring built alt-min/prescribed aux assumptions WITHOUT the COI table
   (the batch path always attached it), so the alt-min REPROJECTION fell
   back to mortality-derived COI (~10× the table rate), collapsed its
   fund, and degenerated the alt-min r-ratio to 1 (GMF ≤ 0 arm) —
   deficiency 4,494.59 instead of 255.37. Fixed to attach the
   basis-appropriate COI table, matching the batch convention.

### Pinned facts (run `a80c749f`, month 24; Alpha/Beta/E unchanged)

| component | value |
|---|---|
| adequacy_ratio (r) | 0.1150 |
| guaranteed_maturity_fund | 35,121.0289 |
| crvm_reserve | 442.6154 |
| **deficiency_addition** | **255.3680** (= alt-min crvm 697.9834 − basic 442.6154) |
| floor_1 (CSV) | 3,714.1969 |
| nsl | 3,714.1969 (CSV binds) |

- The workbook's live deficiency ties the engine EXACTLY (255.3680 =
  AltMinProspective 4,937.2056 × r_alt 0.1414 − basic crvm) — the
  ALT-MIN CHAIN IS NOW ENGINE-VERIFIED end-to-end through LibreOffice,
  closing the PR-3 structural-only limitation.
- m120: deficiency 0 (alt-min crvm ≤ basic; row omitted); NSL = CSV
  25,005.6732. vm20 on this run: DR −10,905.6393, reported 3,714.1969.
- Discovery: the integration tests discriminate the two reserve goldens
  by month-1 premium (300 standard / 275 deficient).

## Maturity golden (`ul_maturity_demo`, maturity 95 — 2026-09-05)

The run whose projection AND reserve paths actually reach `maturity_age`. Every
other golden runs age 35 / maturity 121 under the 360-month inner-loop cap, so
the maturity endowment the cash-flow method now books
(`spec/reserve-horizon-grading/tasks.md`, PR-1 finding) and the workbook's
maturity follow-ups (`completed_features.md`, audit-workbook entry) had nothing
to run against.

- Product **`ul_maturity_demo`** = `ul_reserve_demo` with `maturity_age = 95`
  (one line; pinned by `maturity_demo_product_is_ul_reserve_demo_at_95`).
  Actuary ruling: UL contracts do not mature before 95 — the 65 first proposed
  was rejected.
- `data/contracts/golden_maturity_nb.csv` — one NB policy, M / NS, **issue age
  65**, $250k face, **8,000/yr** (monthly mode, 666.67/month), issued 2025-01-01.
  Issue age 65 puts maturity at policy month **360**, so `projection_months =
  360` reaches it and every inner-loop firing's remaining horizon (≤ 360) runs
  to it. 8,000 was sized by trial: 6,000 goes negative around month 270 (and —
  finding below — keeps marching), 10,000 endows at ~419k (overfunded, no
  NAAR); 8,000 peaks at 130,636.2391 (m276) and endows at 21,621.04.
- `data/sample_runs/golden_maturity_run.json` — the reserve golden's config on
  the new product/contract: same levers (`credited_rate_override = 4.5`,
  `mortality_multiplier = 0.0`, `lapse_scale = 0.0`, `premium_factor = 0.0`),
  monthly inner-loop bases `statutory`, `statutory_model_reg`,
  `statutory_no_deficiency`, `vm20_dr`, `vm20_sr`, `vm20_reported`;
  `airg_2017_baseline` = the 16-scenario CIR test set; tracestore + trace
  capture on.

### Engine finding fixed en route: the ALM march never matured a contract

`AlmOrchestrator::step_one_policy` ran `run_cycle_with_overrides` and nothing
else — no maturity check anywhere under `insurance-core/src/alm/` (the
standalone `project_ul*` loops have one). With maturity 121 nobody could notice.
The first trial ran the 65-year-old to attained 95 with AV 565k still in force.
Fixed: the cycle that carries attained age to `maturity_age × 12` books
`period.maturity_benefit = (AV·inforce − loan).max(0)` and sets `inforce = 0`;
`BlockCashFlows.maturity_benefits_paid` (new, serde-default) flows into
`net_cash_flow`, the `block_month_result` event and the per-policy
`policy_monthly_period.maturity_benefit` row. **Not done (follow-ups, recorded
in `completed_features.md`):** the ledger has no maturity-benefit category or
account (`X5020` is "Commission Expense" in `chart_of_accounts.rs` while mapped
to surrenders — both since fixed: X5050 on 2026-09-06, X5060 for surrenders on
2026-09-07), so the endowment leaves the asset side unposted; the ClickHouse
block-liability row's `total_maturity_benefits` column landed as migration 17
(applied to the cluster 2026-09-05; the engine writes it and the Go audit
readers source it from `policy_monthly_period`) — run `20de1d1b…` predates it
and reads 0 there, so re-run the golden for a row that carries 21,621.04. The
third gap the trials exposed — the ALM march had **no negative-AV lapse** (the
6,000/yr trial marched to −271k at month 359 in force) — is **fixed**: both
policy loops now apply the standalone rule (`AV < 0 && !nlg_active` ⇒ retire,
no cycle, no diagnostic) before stepping, and the same pre-cycle check
retires an **overloan** contract (loan balance over cash value; unconditional,
as in the standalone loops) — the ALM now carries every termination the
standalone march has.

### Pinned facts (dry-run `block_month_result` stream; per-contract == pool, inforce ≡ 1)

| month | total_account_value | maturity_benefits_paid | net_cash_flow | policy_count |
|---|---|---|---|---|
| 1 | 389.2912 | 0 | 425.8333 | 1 |
| 12 | 6,121.8213 | 0 | 545.8333 | 1 |
| 240 | 126,379.4838 | 0 | 570.8333 | 1 |
| 276 (peak) | 130,636.2391 | 0 | 570.8333 | 1 |
| 359 | 25,177.7246 | 0 | 570.8333 | 1 |
| **360** | **0** | **21,621.0437** | **−21,050.2103** | **0** |

- Month 360 is the maturity cycle: premium 666.67 and charges 95.8333 still
  run (the standalone loops do the same), then the survivors' AV endows and the
  contract retires — `policy_count` 0 and AV 0 from that month on. No maturity
  benefit on any earlier month.
- Death claims are 0 throughout (`mortality_multiplier = 0`); the AV decline
  from month 276 is COI at attained 88–95 on a ~120–225k NAAR.
- Pinned by `engine_maturity_golden_endows_and_retires_at_360`
  (`tests/engine_integration.rs`).
- Persisted runs: `20de1d1b-1322-488d-9357-f3f35d1b0065` (2026-09-05, first
  run, **predates migration 17** — its block row reads 0 maturity),
  `affcd92f-0a2d-481f-930b-c6685e425a83` (same day, column-aware engine, but
  before the legacy inner loops valued the endowment), `9be9cc02-0816-43ec-a6a0-3c3595fe5127` (2026-09-06: endowment in every
  benefit path, commutation pure-endowment term, X5050 ledger posting), and
  the current pin **`305d753e-5fec-41c3-a67d-2261dbcfaa0f`** (same engine +
  the `pv_maturity_benefit` breakdown component) — build the workbook
  maturity legs against `305d753e`; and the 2026-09-16 re-pin
  **`fbe5565e-bccc-4eee-ab1a-74d233b1065f`** (`guaranteed_gpv` rename,
  block-level SR, reserve-carry-path columns — see the re-pin note under the
  reserve-level pins; every other basis bit-identical to `305d753e` across
  all 360 months). Verified on `305d753e`:
  `block_liability_monthly` m360 `total_maturity_benefits` 21,621.0437 /
  `net_cash_flow` −21,050.2103 / `policy_count` 0 (the only nonzero maturity
  row); `policy_monthly_period` m360 `maturity_benefit` 21,621.0437 =
  `eom_account_value`.
- **Ledger (runs `9be9cc02`, `305d753e`)**: month 360 posts `DR X5050 Maturity Benefits
  Paid 21,621.04 / CR A1010` beside the month's premium and expense entries;
  the run's journal balances to 0 (721 A1010 rows, 360 R4010, 360 X5040, 1
  X5050). Run `d052f72e` (same engine minus the binary's ledger-assembly
  fix) shows the gap the fix closed: no X5050 row at all.

### Reserve-level pins (`block_reserve_monthly`, run `305d753e`, month 359 = last firing)

The contract retires on the month-360 cycle, so month 359 is the terminal
reserve. Every CSV-floored basis lands on the account value — the FR-5
terminal-convergence statement on real data:

| basis | m359 |
|---|---|
| statutory (`ul_crvm_model_reg`) | 25,177.7246 |
| statutory_model_reg | 25,177.7246 |
| statutory_no_deficiency | 25,177.7246 |
| vm20_dr / vm20_reported (+ `_dr`) | 25,177.7246 |
| vm20_sr / vm20_reported_sr | **0** on `fbe5565e` (block-level GPVAD since 2026-09-10; was 25,177.7246 per-policy on `305d753e` — re-pin note) |
| vm20_reported_npr | 766.6006 |
| **guaranteed_gpv** (was `no_lapse_guarantee` 3,086.7940 on `305d753e`) | **24,654.0524** on `fbe5565e` |
| **best_estimate** | **24,098.5039** |

- 25,177.7246 = `eom_account_value(359)` = CSV (no surrender charge at policy
  year 30, no loan). The CFM prospective one month out is the discounted
  endowment + one month of claims − the last premium, below CSV, so the floor
  binds — by design (`csv_floor` gross of loan; `reserve_grading::terminal_value`).
- **`best_estimate` — re-pinned 24,098.5039 (was 2,775.1203 on `affcd92f`).**
  The best-estimate basis runs the legacy PV-accumulating
  `project_inner_loop` (`pv_benefits − pv_premiums`, no floor). The old pin
  was one month of death claims at attained 94 — the loop projected to
  `maturity_age` and paid nothing there. It now books the endowment on the
  maturity cycle at that month's discount factor
  (`legacy_inner_loop_values_the_endowment_before_maturity`): the survivors'
  AV one month out plus the month's best-estimate death claims less the last
  premium. `no_lapse_guarantee` (PV − AV, floored at 0, same loop on the
  guaranteed basis) moved 0 → 3,086.7940 for the same reason on `305d753e`;
  that basis is now `guaranteed_gpv` — re-pin note below.
- No reserve rows at month 360 — the policy is out of force before the firing.

#### Re-pin 2026-09-16 (run `fbe5565e-bccc-4eee-ab1a-74d233b1065f`)

Same config, the engine at `master` after #177. Three things moved since
`305d753e`, each by design; nothing else did — every other basis is
bit-identical across the whole 360-month path (max |Δ| ≤ 3.5e-10, the
commutation suffix sums of #173).

- **`guaranteed_gpv` = 24,654.0524.** The basis formerly named
  `no_lapse_guarantee` was renamed (its value was never a no-lapse
  guarantee — the product has none) and its method changed to
  `gpv_guaranteed_continue_premiums_floored`: PV(benefits) − PV(premiums)
  on the guaranteed basis, actual premiums continued, floored at 0, and
  **no longer less the account value** (actuary ruling 2026-09-15). One
  month before maturity that is the actual fund carried one month on the
  guaranteed basis — the month's guaranteed-mortality claims at attained 94
  plus the survivors' endowment of the fund, discounted — less the last
  666.67 premium: ≈ 24,654, beside the CFM prospective 24,515.60 that
  reprojects the same fund on the valuation basis. That is the plausibility
  check. The old 3,086.7940 was the same quantity less the AV.
- **`vm20_sr` / `vm20_reported_sr` = 0 at m359.** recipe-path-gpvad PR-3
  (2026-09-10) made the SR the block-level VM-20 scenario reserve (starting
  assets + greatest present value of accumulated deficiency, CTE(70)) by
  default; the reserve golden's note at the top of that section describes
  it and this golden was not re-pinned then. On this contract the block SR
  is 0 through month 35, positive from month 36 to 348 (peak 91,072.7964 at
  month 305), and 0 again at months 349–359 — the assets cover. The
  per-policy floored NSL it replaced was the CSV at every month (25,177.72
  at m359). `vm20_dr` and `vm20_reported` are unchanged: the DR dominates
  the reported max at every month.
- **reserve-carry-path columns** (migration 27): `source`, `release`,
  `accrual`, `true_up`. On a monthly firing schedule every recipe-basis row
  is `source = 'fired'` with the three movement legs 0 — there is nothing to
  carry. The `vm20_reported*` and `vm20_sr` rows carry an empty `source`:
  they are written by the selected-max / block-SR path, not the firing
  helper. Closed the same day (migration 28): those rows now read
  `source = 'struck'` — computed outside the carry, no movement split — and
  the audit policy's `policy_reserve_breakdown` carries per-month provenance
  components (`reserve`, the three legs, one-hot `source_*`).
- **Pure endowment in the commutation (2026-09-06):** `CommutationPath.maturity_value`
  + `pv_maturity_benefit_at_issue()` (= `l[n]·v^n·M`, emitted as the
  `pv_maturity_benefit` breakdown component) now enter PV(B), Beta and the
  prospective. On every pinned golden the term is exactly 0 (maturity 121,
  `q_m[n−1] = 1 ⇒ l[n] = 0`), so Alpha 1,070.3622 / Beta 292.6339 / E
  1,863.6190 and the NPR pins are bit-identical. On this product the two
  statutory constructs split, and the split is the point:

  | (run `305d753e`) | `statutory` = `ul_crvm_basic` | `statutory_model_reg` |
  |---|---|---|
  | at-issue guaranteed track | `HybridLegacy`: seed = gross annual premium, recurring = **face/100** (`affinity.rs` `target_premium`) | `LevelModal` at the solved **GMP** — endows for the specified amount by construction |
  | track at 95 | exhausts (M = 0) | GMF 248,554.2905 |
  | `pv_maturity_benefit` (at issue) | **0** | **10,049.3868** |
  | Alpha / Beta / E | 3,551.1882 / 733.9615 / 2,947.6908 (bit-identical to the pre-term run) | 3,551.1882 / **804.5605** (was 733.9703) / 2,947.7226 |
  | prospective at m359 | 844.6538 (one month of guaranteed mortality cost) | **245,765.4372** (≈ GMF × v — the endowment) |
  | r(359) · crvm · NSL | 1 · 844.65 · 25,177.7246 (CSV binds) | 0.1013 · 24,895.2231 · 25,177.7246 (CSV binds) |

  So "a golden whose guarantees survive to maturity" is the Model Reg basis
  of THIS golden: the GMP-funded track survives by definition, and the
  term is live there (Beta +70.59, prospective +244,894 at m359 vs the
  pre-term run `affcd92f`). Under `ul_crvm_basic` no realistic contract can
  reach it — the at-issue track is funded at face/100 per year regardless of
  the policy's premium (the workbook's Guar-Projection transcribes exactly
  that), so a 65-year-old's guaranteed track exhausts long before 95; a
  100k / 6,000-per-year trial (run `fc79d05e`, not kept) confirmed
  `pv_maturity_benefit` = 0 on the basic basis and 4,019.7547 on model-reg
  while its outer fund endowed 296,697.65 on a 100k face — the
  endowment-shaped product this repo does not model as a golden. The CFM
  bases carry the endowment on every construct because they reproject from
  the actual fund (vm20 prospective at m359 = 24,515.6035). Workbook:
  `MaturityValue` (= MAX(0, per-contract EOM AV at month n), mirroring the
  engine) / `EndowPv` scalars (rows 18–19 of each commutation sheet) fold into
  `PV(B)`, `BetaClosed`, `PvDbAtV` and the Reserve sheet's basic prospective;
  on the GMP-Commutation stack `EndowPv` ties to `pv_maturity_benefit` =
  10,049.3868.

### Workbook maturity legs (2026-09-06, verified through LibreOffice recalc on runs `6fd9816f` / `aab1a343`)

- **`maturity_benefit` quantity** on every registry column set (Projection,
  Solve-Projection, Guar-Projection): `IF(mo ≥ (MaturityAge − IssueAge)·12,
  MAX(eom_av − LoanBalance, 0), 0)` — per-contract tie-out against
  `policy_monthly_period.maturity_benefit` (pool ÷ eom_inforce). Ties
  **21,621.0437 at m360** and 0 at m359; on the 240-month audit golden it
  ties 0 = 0 throughout.
- **GMF-Projection `maturity_vm20` column**: on the reprojection's maturity
  row, `MAX(eom_av − LoanBalance, 0) × survivors after lapse and mortality`;
  `pv_net_vm20` = (death + surrender + maturity − premium) × v — the
  `compute_cash_flow_prospective` walk with the endowment.
- **Terminal cross-check** on the Reserve sheet (rendered when the run reached
  the last firing): V_T = per-contract EOM AV at month T−1 (gross of loan,
  `reserve_grading::terminal_value`) vs the engine's `nsl` at that firing —
  **25,177.7246 = 25,177.7246**.
- **Two defects fixed en route:** (1) the Go loader read `maturity_age` from
  `[product]`, but the engine schema has it at the TOML **root** — the
  workbook silently defaulted `ul_maturity_demo` to 121 (a 672-month horizon
  on every maturity-horizon sheet); root now wins. (2) `goldenRunID` picked
  the latest 240-month / 300-premium run, which since 2026-07-23 has been the
  xxx-axxx **ULSG** golden (month-1 expenses 143 vs 222.5) — the in-process
  tie-out had been failing on 23 quantities; the selector now keeps the
  `ul_standard` / `ul_reserve_demo` blocks.
- `TestMaturityGoldenWorkbookLegs` (integration tag) pins all of the above
  in-process, then — where `soffice` is on PATH — runs the full `RunGate`
  (tie-out + reserve + Model Reg + VM20 phases) on the recalculated file.

#### LibreOffice gate (2026-09-06; `scripts/audit_workbook_gate.sh` now runs five legs)

Re-runs of the maturity and GMF-demo goldens on the current engine, gated
through headless LibreOffice (`--sampled`, 33 periods):

| leg | run | tie-out | reserve gate | Model Reg gate | VM20 |
|---|---|---|---|---|---|
| maturity | `6fd9816f-2f23-4022-b485-3bb53755dd7d` | PASS | invariant −0.000000 at Beta **733.9615**; re-solve 733.9700 (Δ 0.0085) | GMP 810.0022233399/mo residual 0.0000, NoSnap bit-exact; **`EndowPv` ties `pv_maturity_benefit` 10,049.3868** | PASS |
| GMF demo | `aab1a343-13b3-4d95-8975-9edc9950b8e8` | PASS | invariant −0.000000 at Beta **292.4813**; re-solve 292.4900 (Δ 0.0087) | GMP 330.5825482888/mo residual 0.0000; `EndowPv` ties 4,019.7547 | PASS |

The audit / solve / reserve legs re-passed unchanged in the same session
(residual 168,404.8132 → re-solve 3,728.33; Beta re-solve 292.6400).

Two more findings, both fixed before the gate would pass:

- **The workbook's `annuity_wl` was the textbook infinite-horizon identity**
  `(1 − Ax)/d`, not the engine's finite-horizon `(1 − Ax − ₙEₓ)/d`
  (design §2.2). Invisible on every maturity-121 golden (`q_m[n−1] = 1 ⇒
  l[n] = 0 ⇒ ₙEₓ = 0`); on the maturity-95 golden `l[n] > 0` and the
  closed-form Beta came out **678.62 against the engine's 733.96** — the
  first time the recalc gate failed on arithmetic rather than a transcription.
  Fixed on every commutation sheet: `(1 − ax − (lN/l)·(discN/disc))/pDm` with
  `lN = l[n−1]·(1 − q_m[n−1])`, `discN = disc[n−1]·(1+i)^(−1/12)`, blanked
  past extinction (`IF(l=0,"",…)`).
- **`cmd/audit-workbook` had no Model Reg wiring.** The integration helper
  built the GMP-Projection / GMP-Commutation sheets; the CLI (and therefore
  every scripted gate leg) built only the reserve + VM20 stacks, so the one
  place the pure endowment is live had never been through LibreOffice. The
  CLI now detects `statutory_model_reg` emissions (`guaranteed_maturity_premium_modal`
  + `alt_min_gmp_modal` at the valuation month) and loads them exactly as the
  test does; the Model Reg block gained the `Pure endowment PV at issue`
  tie row (`=GmpEndowPv` vs `pv_maturity_benefit`).

Operational: `RecalcWorkbook` retries once on LibreOffice exit 81 (the
first-run profile-initialisation failure of a fresh AppImage); the gate here
ran off an extracted `LibreOffice-still` AppImage on PATH, no system install.

## GMF demo golden (`ul_maturity_demo`, overfunded — 2026-09-06)

Kept on the actuary's instruction as a **GMF demonstration**, not as a
product shape the business writes: a 100k specified amount funded at 6,000
per year from 65 endows for ~3× face at 95. Its purpose is to show both
statutory at-issue constructs side by side on a contract whose *actual*
guaranteed track survives to maturity.

- `data/contracts/golden_gmf_demo_nb.csv` — one NB policy, M / NS, issue
  age 65, **$100k face, 6,000/yr** (500/month), issued 2025-01-01;
  `data/sample_runs/golden_gmf_demo_run.json` — the maturity golden's config
  on that contract (360 months, monthly inner-loop bases, tracestore on).
- Persisted run: **`fc79d05e-278e-446c-a256-6c00ceab9c18`** (2026-09-06,
  same engine as `305d753e`).

### Pinned facts (dry-run `block_month_result`; per-contract == pool)

| month | total_account_value | maturity_benefits_paid | policy_count |
|---|---|---|---|
| 1 | 305.9561 | 0 | 1 |
| 120 | 61,009.4846 | 0 | 1 |
| 240 | 156,770.5070 | 0 | 1 |
| 300 | 219,712.8055 | 0 | 1 |
| 359 (peak) | 295,198.6480 | 0 | 1 |
| **360** | **0** | **296,697.6454** | **0** |

Monotone to the last cycle — once the fund clears the face the corridor
death benefit rides the AV and COI drag vanishes. Pinned by
`engine_gmf_demo_golden_endows_above_face_at_360`. Ledger: month 360 posts
DR X5050 296,697.65 / CR A1010.

### Reserve-level pins (run `fc79d05e`, month 359 = last firing)

| basis | m359 |
|---|---|
| statutory / model_reg / no_deficiency | 295,198.6480 (CSV binds) |
| vm20_dr / reported (+ `_dr`) | 296,089.5992 |
| vm20_sr / vm20_reported_sr | **0** on `08d05ccc` (block-level GPVAD; was 296,089.5992 per-policy on `fc79d05e`) |
| vm20_reported_npr | 306.6402 |
| best_estimate | 296,223.9061 |
| **guaranteed_gpv** (was `no_lapse_guarantee` 0 on `fc79d05e`) | **296,092.3103** on `08d05ccc` |

Re-pin 2026-09-16, run **`08d05ccc-c66d-4726-8d0b-882671e1317f`** (same
config, engine at `master` after #177): the same three moves as the maturity
golden's re-pin note, nothing else — every other basis is bit-identical to
`fc79d05e` across all 360 months (max |Δ| = 0). `guaranteed_gpv` no longer
subtracts the AV, so on the overfunded contract it is the endowing fund
carried one month less the last 500 premium (296,092.31, beside the CFM
296,089.60 and best-estimate 296,223.91); the old `no_lapse_guarantee` was 0
because the AV exceeded the guaranteed-basis PV. The block-level `vm20_sr` is
0 through month 71, positive from 72 to 348 (peak 278,130.7681 at month 348),
0 at 349–359.

The two statutory constructs on the same contract:

| | `statutory` = `ul_crvm_basic` | `statutory_model_reg` |
|---|---|---|
| at-issue track | face/100 = 1,000/yr recurring → exhausts | GMP 3,966.9906/yr (`guaranteed_maturity_premium_annualized`) → endows |
| `pv_maturity_benefit` (at issue) | **0** | **4,019.7547** |
| Alpha / Beta / E | 1,420.4753 / 292.4813 / 1,336.1500 | 1,420.4753 / **320.7209** / 1,336.1626 |
| GMF: m1 (from issue) / m359 | 69,861.6152 / 291,867.3143 (reprojected actual-premium track) | 115.9328 / **99,415.5294** (GMP track ≈ face at 95) |
| prospective at m359 | 342.5374 | **98,310.8509** (≈ GMF × v) |
| r(359) · crvm | 1 · 342.54 | 1 · 98,310.85 |

- Under `ul_crvm_basic` the r-ratio denominator is the *actual-premium*
  reprojection (`RRatioFlexUl { reprojected }`), which does survive here
  (291,867 at m359) — but the Alpha/Beta solve runs on the face/100 track,
  which does not, so the pure-endowment term stays 0 even on this contract.
- Under Model Reg the GMP track endows for the specified amount by
  construction: `pv_maturity_benefit` 4,019.75 at issue, and one month before
  maturity the prospective is the discounted GMF (98,310.85). The workbook's
  GMP-Commutation `EndowPv` ties to 4,019.7547 here.
- Every CFM basis carries the actual endowment (vm20 DR 296,089.60 ≈
  296,697.65 × v less the last premium and charges).


## VM-20 DR walk re-tied (2026-09-29)

The VM20 sheet's DR row had failed on every reserve leg since two engine
changes the walk never followed:

- **The survivorship floor** (spec/inforce-threshold, `f4d12bf`, 2026-09-17):
  a path runs until inforce < 1e-12, not ≤ 0.5. On the reserve golden that
  was 3,338.97 of the gap, the months beyond the old 0.5 break. The
  GMF-Projection live flags carried the same 0.5, which is what broke the
  maturity legs' GMF.
- **Projected company expense** (spec/reserve-expenses): the CFM discounts the
  bundle's expense, which the walk never booked. That was 1,908.51 of the gap.

Fixed on both sides. The engine now charges expense at the start of the month
(the opening lives carry the per-policy charge and the month's expected deaths
and surrenders). A reprojection inflates calendar-anchored expense from the
valuation date, and issue-anchored inflation is refused. The engine emits the
DR firing's inflation factors (`expense_inflation_{k}`). The walk has two new
columns: `expense_inflation (engine)`, a blue input, and `expense_vm20`. The
four `Vm20Exp*` inputs are the bundle's maintenance amounts × the §9 1.05
margin: 94.50 per policy per year, 472.50 per death, 78.75 per surrender, and
2.1% of premium paid. The registry's `interest` is floored at zero, as the
engine's `credit_interest` is. That only bites once the AV is negative, which
is where the maturity leg's GMF path ends.

**Verified on guarantee-stripped data.** On today's `data/`, all three
reserve-leg products carry `[basic_no_lapse_guarantee]`, so their VM-20
reprojections pay the keep-in-force premium (#214), which the walk did not
yet transcribe. (Superseded: see "Keep-in-force premium on the VM-20
reprojection" below, where the real data ties.) The figures below are the same runs with that section
removed from `ul_reserve_demo` / `ul_maturity_demo`, so the reprojection pays
the planned premium. Every gate passes on all three legs (tie-out, reserve,
VM20, Model Reg). The audit and solve legs pass on the real data.

| leg | run | DR prospective (workbook / engine) | reported | GMF (basic) |
|---|---|---|---|---|
| reserve | `d4ca28b5` | −6,874.2410 / −6,874.2410 (Δ 1e-10) | 4,263.6497 | 50,169.1021 |
| maturity | `639cf3ea` | 17,458.3507 / 17,458.3507 | 17,458.3507 | −216.3452 |
| GMF demo | `74029dda` | 8,435.9985 / 8,435.9985 | 9,555.7437 | 37,381.0973 |

The maturity leg's GMF is negative. Past the 0.5 floor the guaranteed
reprojection runs until its AV goes negative, and the r-ratio then reads 1.

## `ul_crvm_basic` retired (2026-09-29)

The actuary retired the `r_ratio_flex_ul` denominator: the last fund of an
actual-premium reprojection, which is not a guaranteed maturity fund. The
same reasoning retired the two recipes that used it, `ul_crvm_basic` and
`ag38_section_8d_shadow_fund`.
- **Maturity golden:** issue age 65, Option A, $8,000 a year. The guaranteed
  reprojection peaks at 94,527 at age 84, runs dry at age 91 (month 321), and
  reported GMF = −216.35, so r = 1.
- **Where the 360-month cap bound:** it read a mid-life fund, for example
  50,169 at age 77 on the reserve golden.
- **The Model Reg GMF instead:** it comes from the GMP-funded track, which
  endows the specified amount by construction. The GMP solve residual is
  0.0000 on the maturity golden.

**Workbook changes:**
- The basic chain now demonstrates `statutory_no_deficiency`
  (`ul_crvm_no_deficiency`): the hybrid at-issue Alpha/Beta/E, whose values
  are bit-identical to the retired basis's, plus unity r, the Zero and CSV
  floors, and NSL.
- The r-ratio, the alt-min overlay and the tabular floor are demonstrated on
  the Model Reg chain.
- AltMin-Commutation is gone, and the alt-min inputs now come from the Model
  Reg recipe.
- GMF-Projection is now VM20-Projection (the DR walk only), built on VM-20
  runs.
- ULSG gained a `statutory_no_deficiency` basis to host the basic stack.
- The ULSG and xxx goldens name their outer-loop bundle, which the dropped
  `statutory` basis used to supply.

**Verified through LibreOffice** on guarantee-stripped data (the
keep-in-force PR is still pending). Every gate passes on all five reserve
legs, and the full `-tags integration` suite passes. Month-24 figures:

| leg | run | basic chain NSL | Model Reg GMF(v) / r / CRVM / deficiency | reported (NSL) |
|---|---|---|---|---|
| reserve | `6e88b9b8` | 4,263.6497 | 4,896.8663 / 0.9464 / 3,644.1153 / 0 | 4,263.6497 (CSV floor) |
| maturity | `2e715d45` | 11,393.4057 | 13,966.1503 / 0.8867 / 4,748.6885 / 0 | 11,393.4057 (CSV floor) |
| GMF demo | `eb082b3d` | 9,555.7437 | 5,588.2548 / 1 / 2,309.8839 / 0 | 9,555.7437 |
| deficient | `e6d0696b` | 3,850.4959 | 4,896.8663 / 0.8244 / 3,174.5014 / **0** | 3,714.1969 |
| ULSG | `a5f8e22a` | 7,826.1875 | 4,232.8054 / 1 / 3,850.4959 / **1,086.7097** | 7,826.1875 |

- **Maturity leg:** the CRVM moved from 4,841.52 to 4,748.69, but the CSV
  floor binds at month 24, so the reported reserve does not move.
- **Deficient golden:** it no longer fires. Its gross 275 a month is below
  Beta 292.63, but the Model Reg gate compares the GMP (381.80 a month), so it
  stays closed (DEC-303). The ULSG golden is the fired-gate demonstration.
- **Integration discovery:** `reserveRunIDByPremium` finds a run by the
  newest `statutory_no_deficiency` alpha row at a $300 month-1 premium. The
  ULSG golden matches that too, so pin `AW_RESERVE_RUN_ID` when the ULSG run
  is newer. This collision predates the retirement.

## Keep-in-force premium on the VM-20 reprojection (2026-09-29)

Since #214, reserves honour no-lapse guarantees. All three VM-20 reserve-leg
products carry `[basic_no_lapse_guarantee]` (60 months, the `ul_standard_mmp`
table), and the DR recipe states `guaranteed_policy_premium =
"keep_in_force"`. Their DR reprojection therefore pays the keep-in-force
premium, not the planned premium.

**How VM20-Projection transcribes it:**
- **Premium:** the Minimum Monthly Premium while `mo ≤ BasicNlgMonths`.
  After that, the engine's `plain_cv_gap` backward-walk solve, term for term.
  The COI is taken on the start-of-month amount at risk: the prior row's
  undiscounted death benefit (for the first row, the outer path's at
  ValuationMonth) less the opening AV. Guaranteed interest and load apply,
  and the target is surrender charge + loan + $0.01.
- **Path break:** the live flag drops the negative-AV break; the month's
  premium cures a negative AV.
- **MMP:** comes from the policy's `minimum_monthly_premium` column, else the
  table rate at issue age × face / 1,000. Both are blue inputs on Assumptions
  (`BasicNlgMonths`, `MinimumMonthlyPremium`).
- **Hard errors:** an enhanced guarantee, or a `gmp` DR recipe on a
  guaranteed policy.

**Verified on the real data:** `make audit-workbook-gate` passes every leg.
The DR prospective at month 24 (workbook = engine, |Δ| ≤ 1e-10):

| leg | MMP / month | DR prospective | premium m61 / m120 |
|---|---|---|---|
| reserve | 195.00 | 492.1509 | 0 / 144.62 |
| maturity | 270.00 | 21,685.6592 | 0 / 409.47 |
| GMF demo | 108.00 | 13,632.4816 | 0 / 0 |
| deficient | 195.00 | −92.3271 | 0 / 144.62 |

After the guarantee period the fund carries each policy until the solve
first binds. No live month opens with a negative AV on these goldens.

**Negative-AV check.** A scratch copy of the reserve golden with a $1 policy
MMP (the contract's `minimum_monthly_premium` column, which overrides the
table) exercises that branch. The AV goes negative in month 60, and months
61–63 open negative and are cured. (Superseded below: the engine's solve left
month 61 at −3.14, because a percentage surrender charge on the negative
opening AV came out negative and pulled the cure target below zero.) This check found one more
registry gap: the engine floors the AV at zero in the amount at risk
(`CalculateNAAR`), and the registry's `nar` did not. With the floor, the DR
ties at 689.5782 (|Δ| 1e-11, was $0.0025).

### A negative AV is carried only under a guarantee (2026-09-29)

The actuary's ruling: premium is the only way back from a negative AV, and
without a no-lapse guarantee the policy lapses with no value.

- **The surrender charge floors at zero.** `get_charge` takes the fund floored
  at zero, so a charge on a negative fund is nothing, not a credit. The
  registry's `surrender_charge` and the three CSV-floor formulas follow.
- **The lapse rule under keep-in-force.** A month may open negative only if
  the previous month opened protected; its solved premium must restore the
  value, and a negative value carried out of an unprotected month lapses. On
  the DR walk this is `live` while `beg_av ≥ 0` or `mo ≤ BasicNlgMonths + 1`.

**$1-MMP check.** Month 60 ends at −65.1662. Month 61 opens there, its
surrender charge is 0, the keep-in-force premium is 325.3647, and it ends at
+0.1116: cured, a little above the $0.01 target because of the one-step
solve's usual overshoot. The DR ties at 689.5577 (|Δ| 1e-11). The four real
goldens never open negative, so their figures above do not move.

## VM-20 full-horizon NAER, NGE crediting & current-basis cutover (#300 / WS-7, 2026-11-18)

All seven `vm20_*` library recipes were cut over from `projection_basis = "guaranteed"` + `Constant` NAER (`4.25%`) + `RecipeValuationPremium` SR discounting to:
- `projection_basis = "current"` + `nge_crediting = { target_spread = 0.0150, lag_months = 0 }` (`i_cred(t) = max(g_min, NAER(t) − 0.0150)` per VM-20 §7.C),
- `MultiTenorRollover` NAER (`50% 7Y + 50% 20Y` Treasury + `150 bps` over `180m` runoff per VM-20 §7.E.1.a, evaluating at flat portfolio NAER `4.25%` when standalone `vm20_deterministic_reserve` runs without a bound scenario),
- `sr_discount = "vm20_treasury_105"` (`1.05 × 1Y Treasury` per-policy SR discounting per VM-20 §5.B / §7.H.4).

Outer AV, CSV (`floor_1`), NPR (`floor_2`), and all CRVM / Model Reg bases are bit-identical. Under `projection_basis = "current"` (`2.75%` unbound NGE credited rate, current COI, `4.0%` load, `$0.25/unit`), post-NLG account values sustain longer with much smaller `keep_in_force` cure premiums, lifting `DR prospective` above CSV at month 24. Verified via headless LibreOffice `RunGate` on all four VM-20 goldens (`ReserveGate = PASS`, `ModelRegGate = PASS`, `Vm20Gate = PASS`):

| leg | DR prospective m24 (before → after) | |Δ| workbook vs engine | SR (`block_sr`) m24 | Reported (`block_reported`) m24 |
|---|---|---|---|---|
| reserve | 492.1509 → **5,430.9997** | 9.19e-11 | **4,687.3413** (NSL CTE: 5,399.2930) | **4,847.8325** (`block_dr` on scen 1) |
| deficient | −92.3271 → **4,859.3232** | 9.19e-11 | **4,143.4988** (NSL CTE: 4,828.9902) | **4,300.0155** |
| maturity | 21,685.6592 → **26,113.7275** | 1.24e-10 | **30,178.6868** | **30,178.6868** |
| GMF demo | 13,632.4816 → **15,321.9875** | 1.84e-10 | **16,719.4631** | **16,719.4631** |
