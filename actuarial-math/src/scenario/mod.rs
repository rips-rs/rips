//! Stochastic economic scenario generation.
//!
//! Implements a 3-factor Cox-Ingersoll-Ross (CIR) interest rate model in the
//! **GOES-style** of the NAIC Generator of Economic Scenarios — a real-world
//! generator with an optional negative-rate floor, dynamic Mean-Reversion Point,
//! and explicit factor loadings (esg-cir-goes S2). It is **not** the proprietary
//! Conning GOES generator and is not calibrated to it. Produces monthly yield
//! curves, short rates, and optional correlated equity returns for use in
//! statutory reserving (VM-20, VM-21) and asset adequacy testing.
//!
//! # Usage
//!
//! ```ignore
//! use actuarial_math::scenario::{ScenarioConfig, CirFactorParams, ScenarioGenerator};
//!
//! let config = ScenarioConfig {
//!     factors: [
//!         CirFactorParams { kappa: 0.1, theta: 0.03, sigma: 0.02 },
//!         CirFactorParams { kappa: 0.5, theta: 0.01, sigma: 0.01 },
//!         CirFactorParams { kappa: 1.0, theta: 0.005, sigma: 0.005 },
//!     ],
//!     correlation: [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]],
//!     initial_factors: [0.03, 0.01, 0.005],
//!     equity: None,
//!     credit_spread: 0.01,
//!     projection_months: 360,
//!     num_scenarios: 1000,
//!     seed: 42,
//!     tenors: ScenarioConfig::standard_tenors(),
//! };
//!
//! let generator = ScenarioGenerator::new(config)?;
//! let scenarios = generator.generate(); // Vec<GeneratedScenario>
//! ```
//!
//! Each `GeneratedMonth` exposes `factor_values` for inner-loop
//! re-calibration at future time steps.

pub mod airg;
pub mod asset_class;
pub mod cir;
pub mod config;
pub mod credit;
pub mod dirsa;
pub mod equity;
pub mod equity_classes;
pub mod generator;
pub mod goes_verify;
pub mod prescribed_vm20;
pub mod riskneutral;
pub mod vul_returns;

pub use airg::{AirgConfig, AirgReader, TenorFile};
pub use asset_class::AssetClass;
pub use config::{CirFactorParams, EquityParams, Measure, ScenarioConfig};
pub use credit::{
    CreditCycleConfig, CreditModelConfig, CreditMonth, CreditPreset, CreditRating,
    CreditSpreadPath, ExcessReturnConfig, MigrationScenario, RatingMigrationConfig, RatingPath,
    generate_credit_path, simulate_migration,
};
pub use dirsa::{
    DirsaScenarioSet, DirsaScenarioViews, MonthView, ScenarioView, ShockedScenario,
    ShockedScenarioSet, TreasuryRateShock,
};
pub use equity_classes::{
    AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig, RateDerivedKind,
    vul_return_assumption_from_scenario, vul_return_assumption_from_scenario_strict,
};
pub use generator::{
    DerivedKey, GeneratedMonth, GeneratedScenario, ScenarioGenerator, load_cir_set,
};
pub use prescribed_vm20::{PrescribedVm20Config, PrescribedVm20Generator, UltimateCurve};
pub use riskneutral::{
    MartingaleReport, OptionKind, black_swaption_price, bond_martingale_test, bs_call_price,
    bs_put_price, calibrate_equity_vol, cir_zcb_prices, equity_martingale_test,
    mc_equity_option_price, mc_swaption_price, norm_cdf,
};
pub use vul_returns::VulReturnAssumption;

/// Stream namespace IDs for [`scenario_rng`].
///
/// Each scenario path uses a 64-bit ChaCha12 stream ID
/// `(namespace << 32) | scenario_index`, keeping correlated, idiosyncratic,
/// credit, and rating-migration streams provably disjoint under the same base
/// `seed`, and preventing stream overlap across adjacent seeds.
pub(crate) const STREAM_MAIN: u32 = 0;
pub(crate) const STREAM_IDIOSYNCRATIC: u32 = 1;
pub(crate) const STREAM_CREDIT: u32 = 2;
pub(crate) const STREAM_MIGRATION: u32 = 3;

/// Construct a version-stable, stream-isolated [`rand_chacha::ChaCha12Rng`]
/// for scenario generation (`#321` / F1).
pub(crate) fn scenario_rng(
    seed: u64,
    namespace: u32,
    scenario_index: u32,
) -> rand_chacha::ChaCha12Rng {
    use rand::SeedableRng;
    let mut rng = rand_chacha::ChaCha12Rng::seed_from_u64(seed);
    rng.set_stream(((namespace as u64) << 32) | (scenario_index as u64));
    rng
}

/// Errors from scenario generation.
#[derive(Debug, thiserror::Error)]
pub enum ScenarioError {
    #[error("Invalid correlation matrix: {0}")]
    InvalidCorrelation(String),

    #[error("Invalid parameters: {0}")]
    InvalidParameters(String),

    #[error("Numerical error: {0}")]
    NumericalError(String),
}
