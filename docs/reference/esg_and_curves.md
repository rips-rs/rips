# Economic Scenario Generation (ESG) and Yield Curves

This document is the consolidated model reference for interest-rate curves,
stochastic economic scenario generation, deterministic rate shocks, credit
spreads, equity return models, risk-neutral valuation primitives, and
scenario-derived assumptions in RIPS (`actuarial-math/src/scenario/`,
`actuarial-math/src/interest/`, and `flexible-engine/src/derived.rs`).

All six stages of the [ESG Gap-Closure Roadmap](../../spec/esg-roadmap.md)
(S1–S6) plus GOES verification and procured GOES loading are implemented.
Every advanced feature is opt-in and preserves byte-identical defaults.

---

## 1. Scenario Sources and Registry

RIPS routes all scenario sources through a single `GeneratedScenario` /
`GeneratedMonth` representation consumed by `ScenarioRunner` and inner-loop
reserve dispatchers (`flexible-engine/src/scenario_registry.rs`,
`spec/engine-scenario-registry/`):

| Source | Module / Loader | Use Case |
|---|---|---|
| **3-Factor CIR (GOES-style)** | `scenario/cir.rs`, `scenario/generator.rs`, `load_cir_set` | Real-world (and Q-measure scaffold) Monte Carlo treasury + equity + credit paths |
| **Procured NAIC GOES (ClickHouse)** | `src/bin/rips-engine/scenario_clickhouse.rs` (`spec/goes-scenario-source/`) | Regulatory NAIC GOES scenarios (14 asset classes + Treasury curves + dated SERT 16 sets); see [procured_goes_scenarios.md](../operations/procured_goes_scenarios.md) |
| **AIRG CSV Reader** | `scenario/airg.rs` (`AirgReader`) | Academy Interest Rate Generator CSV files (interest rates + equity, configurable tenor mapping) |
| **Prescribed VM-20** | `scenario/prescribed_vm20.rs` (`PrescribedVm20Generator`) | Deterministic Scenario 12 and 16-scenario SET set |
| **DIRSA Rate Shocks** | `scenario/dirsa.rs` (`TreasuryRateShock`, `DirsaScenarioSet`) | Deterministic yield-curve stress sets and in-place modifiers over AIRG/CIR sets |

`ReserveRecipe::referenced_scenario_sets()` allows the engine to load,
register, and pre-validate only the named scenario sets a run requires.

---

## 2. Yield Curve Construction and Extrapolation (S1)

Spec: [`spec/esg-curve-construction/`](../../spec/esg-curve-construction/).
Implemented in `actuarial-math/src/interest/` and `insurance-core/src/alm/yield_curve.rs`:

- **Standard Interpolation (`interest/curve.rs`, `alm/yield_curve.rs`):**
  `SpotCurve` and `YieldCurve` interpolate log-linearly on discount factors
  with flat end extrapolation. `DiscountSource` supports `Flat`, `Curve`, and
  `ForwardSeries` (full-horizon NAER/NGE discounting).
- **Smith-Wilson UFR Extrapolation (`interest/smith_wilson.rs`):**
  Extrapolates observed liquid `(tenor_months, spot_rate)` nodes beyond the
  Last Liquid Point (LLP) to an Ultimate Forward Rate (UFR, admitting negative
  rates, $\text{DF} > 1$) over `convergence_period_months` using the continuous
  Wilson kernel, an in-crate Gaussian-elimination $\zeta$ solve, and optional
  EIOPA-style $\alpha$ bisection.
- **Nelson-Siegel & Nelson-Siegel-Svensson (`interest/nelson_siegel.rs`):**
  Parametric curve fitting via dependency-free deterministic Nelder-Mead with
  $\lambda = e^x$ reparameterization (NSS seeded from NS).
- **Consumption:** Exposed directly as `[discount]` modes (`smith_wilson`,
  `nelson_siegel`, `nelson_siegel_svensson`) in assumption bundles (see
  [`assumption_toml_reference.md`](../products/assumption_toml_reference.md#discount))
  and as `UltimateCurve` options for VM-20 Scenario 12.

---

## 3. 3-Factor CIR / GOES-Style Rate Generator (S2)

Spec: [`spec/esg-cir-goes/`](../../spec/esg-cir-goes/),
[`spec/goes-verification/`](../../spec/goes-verification/).
Modules: `scenario/cir.rs`, `scenario/config.rs`, `scenario/generator.rs`,
`scenario/goes_verify.rs`.

- **Model family:** 3-factor extended Cox-Ingersoll-Ross (CIR) model with
  correlated Brownian shocks (Rayon parallel, deterministic seeding). Each
  `GeneratedMonth` retains `factor_values` so inner-loop stochastic reserves
  can re-launch nested scenarios from the exact current state.
- **GOES-style extensions (opt-in):**
  - `FloorMode`: negative-rate-capable dynamic generalized fractional floor.
  - `MeanReversionConfig`: dynamic Mean-Reversion Point (MRP) for long rates.
  - `CurveConstruction::FactorLoadings`: explicit parallel / slope / curvature
    loadings reusing `interest::nelson_siegel`.
  - `ScenarioConfig::goes_style_prescribed()`: prescribed calibration preset.
- **Verification vs. NAIC GOES:** `CirFactor::bond_price` reproduces the GOES
  closed-form bond/yield pricing to floating-point precision
  ($\theta_{\text{goes}} = \kappa \cdot \theta_{\text{ours}}$). With the
  GOES-faithful anchored state fit (`generate_goes_yield_samples_anchored` +
  `goes_stationary_means`), median $|\Delta p_{50}|$ vs. the full GOES
  population drops from 138 bps to 24 bps. RIPS is **not** Conning's
  proprietary GEMS RNG, so path-by-path reproduction is neither claimed nor
  possible. Full evidence: [goes_verification_report.md](../verification/goes_verification_report.md).

---

## 4. Prescribed VM-20 Scenarios (S3)

Spec: [`spec/esg-vm20-prescribed/`](../../spec/esg-vm20-prescribed/).
Module: `scenario/prescribed_vm20.rs`.

- **VM-20 Scenario 12 (`PrescribedVm20Generator::scenario_12`):** Deterministic
  reserve path linearly grading each tenor from the observable initial curve to
  an ultimate curve (`UltimateCurve::SmithWilson` or `Explicit`) over
  `transition_months`, paired with a ~4% deterministic equity path.
- **Stochastic Exclusion Test (`stochastic_exclusion_test_set`):** 16-member
  deterministic SET set (baseline + 15 parallel, slope, curvature, and key-rate
  `TreasuryRateShock`s), plus dated ClickHouse GOES SERT 16 loader (`#300`).
- **Known caveat:** The IUL / Scenario-12 paradox (deterministic ~4% equity
  interacting with capped index segments) is documented inline in
  `scenario/prescribed_vm20.rs`.

---

## 5. DIRSA — Deterministic Interest Rate Shocks

Module: `scenario/dirsa.rs`. Subcommand: `rips-engine run-dirsa`.

Tenor-indexed Treasury yield curve shock primitive supporting parallel shifts,
single-tenor Key Rate Duration (KRD) bumps, steepeners, flatteners, and
butterflies (credit spreads and equity returns pass through untouched):

- **Modifier form (`TreasuryRateShock::apply`):** Layers a shock in place onto
  an existing AIRG/CIR scenario set (configured via `RunConfig.rate_shock`) to
  isolate interest-rate sensitivity while holding scenario dispersion constant.
- **Source form (`DirsaScenarioSet::generate`):** Builds one deterministic
  `GeneratedScenario` per shock from a baseline curve (named preset such as
  `"treasury_20251231"` or inline tenor pairs) for pure stress testing.

---

## 6. Multi-Asset-Class Equity and Regime Models (S4)

Spec: [`spec/esg-equity-regimes/`](../../spec/esg-equity-regimes/).
Modules: `scenario/asset_class.rs`, `scenario/equity.rs`,
`scenario/equity_classes.rs`, `scenario/vul_returns.rs`.

`MultiAssetClassConfig` extends `ScenarioConfig` (mutually exclusive with
single-equity `EquityParams`) with per-class return models, class-class
correlations, and rate-factor correlations via a combined $(3 + C) \times (3 + C)$
Cholesky decomposition, emitting `GeneratedMonth.asset_class_returns`.

Four `AssetClassReturnModel` variants:

1. **`Gbm { mu, sigma }`:** Rate-correlated geometric Brownian motion.
2. **`RateDerived { kind }`:** No extra Brownian draws — `ShortRate` accrues at
   $(1 + r_f)^{1/12} - 1$; `Duration { years }` computes constant-maturity bond
   return $y_{\text{prev}} \Delta t - D \Delta y$.
3. **`RegimeSwitching` (RSLN-2, Hardy):** Two-state (low/high volatility)
   regime-switching log-normal model with persistent per-path regime
   transitions.
4. **`StochasticVolJumps` (Bates / GEMS-style):** Mean-reverting log-volatility
   AR(1) process driving diffusion plus compound-Poisson jumps.

For stateful models (`RegimeSwitching`, `StochasticVolJumps`), the diffusion
shock remains in the rate-correlated Cholesky vector while regime switches,
volatility shocks, and jump arrivals draw from an isolated per-scenario salted
side-RNG so non-stateful configs stay byte-identical. Sample config:
`data/scenarios/equity_regimes_2025.toml`. *(ASOP-56 note: real-world P-measure
only; shipped calibration is illustrative.)*

---

## 7. Stochastic Credit and Rating Migration (S5)

Spec: [`spec/esg-stochastic-credit/`](../../spec/esg-stochastic-credit/).
Module: `scenario/credit.rs` (pure calc, own 7-class + absorbing `Default`
`CreditRating` scale, disjoint `CREDIT_SALT` RNG).

- **Model A — `ExcessReturnConfig` (Stochastic OAS):** Positive mean-reverting
  CIR-style OAS process with monthly excess-return decomposition
  $\text{carry} - D_{\text{spread}} \Delta \text{OAS} - \text{default loss}$.
  When attached to `ScenarioConfig.credit`, drives `GeneratedMonth.credit_spread`
  with rate-correlated flight-to-quality (`rate_beta < 0`).
- **Model B — `RatingMigrationConfig` (`simulate_migration`):** $8 \times 8$
  generator matrix $Q$, monthly transition matrix $P_t = \exp(Q_t \Delta t)$
  (in-crate scaling-and-squaring `matrix_exp`), OU + jump `CreditCycleConfig`
  modulator for downgrade clustering, per-name inverse-CDF rating paths, and
  rating-to-spread mapping.
- **Deterministic baseline:** `insurance-core::alm::credit_spread::GradedCreditSpreads`
  remains the default when `ScenarioConfig.credit` is `None`. Sample config:
  `data/scenarios/credit_2025.toml`.

---

## 8. Risk-Neutral / Market-Consistent Scaffold (S6)

Spec: [`spec/esg-risk-neutral/`](../../spec/esg-risk-neutral/).
Module: `scenario/riskneutral.rs`, `config::Measure`.

- **`ScenarioConfig.measure`:** `RealWorld` (default, P-measure) or
  `RiskNeutral` (Q-measure). Under `RiskNeutral`, single-equity and GBM
  asset-class returns drift at the risk-free rate; `RegimeSwitching` and
  `StochasticVolJumps` under `RiskNeutral` are rejected at validation.
- **Validation & pricing primitives:**
  - `equity_martingale_test` ($\mathbb{E}^Q[\text{DF} \cdot S_T / S_0] \approx 1$)
  - `bond_martingale_test` ($\mathbb{E}^Q[\exp(-\sum r \Delta t)]$ vs. closed-form `cir_zcb_prices`, repricing to ~1 bp)
  - In-crate Black-Scholes (`bs_call_price`, `bs_put_price`), Monte Carlo
    equity option pricer (`mc_equity_option_price`), single-point
    `calibrate_equity_vol`, and Black-76 / MC swaption pricers
    (`black_swaption_price`, `mc_swaption_price`).
- **ASOP-56 scaffold boundary:** CIR parameters are reinterpreted directly
  under Q (no full $P \leftrightarrow Q$ market-price-of-risk transform);
  Q-equity is GBM-only; calibration is single-point (no full volatility
  surface). Sample config: `data/scenarios/risk_neutral_2025.toml`.

---

## 9. Scenario-Derived Assumptions (GOES Blends)

Spec: [`spec/derived-assumptions/`](../../spec/derived-assumptions/).
Module: `flexible-engine/src/derived.rs`. Verification:
[goes_implied_credit_spread.md](../verification/goes_implied_credit_spread.md).

`GoesBlend` expresses an assumption directly as a weighted blend of the 14
procured-GOES asset classes (`BlendMeasure::{TotalReturn, Income, ExcessOverGovt}`),
keeping earned-rate and discount-spread assumptions internally consistent with
each scenario's own credit dynamics. Resolved values are stamped into
`GeneratedMonth.derived` at load and can be inspected pre-run via
`rips-engine assumptions-preview` (`MonthStats` / `BlendPreview` percentiles
and $\text{CTE}_{70}$ / $\text{CTE}_{90}$).
