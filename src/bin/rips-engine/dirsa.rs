//! DIRSA (Deterministic Interest Rate Scenario Analysis) projection.
//!
//! Entry point for the `run-dirsa` subcommand. Parses a `RunConfig` whose
//! `dirsa` field carries a baseline curve and a list of treasury rate
//! shocks, builds a `DirsaScenarioSet`, generates one scenario per shock,
//! and runs the resulting set through the same ALM pipeline used by
//! `run-scenarios`. The shared back half lives in
//! [`super::scenarios::project_against_scenarios`].
//!
//! See `actuarial-math/src/scenario/dirsa.rs` for the underlying primitive.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use actuarial_math::scenario::{DirsaScenarioSet, GeneratedScenario};
use insurance_core::alm::yield_curve::YieldCurve;

use rips::engine::{DirsaBaseline, ProgressWriter};

use super::engine_cache::EngineCache;
use super::scenarios::project_against_scenarios_with_cache;

pub(crate) fn run_dirsa_projection(
    config_path: PathBuf,
    data_dir: PathBuf,
    output_dir: PathBuf,
    job_id: Option<String>,
    reconciliation_mode_override: Option<actuarial_math::common::ReconciliationMode>,
) -> ExitCode {
    let mut cache = EngineCache::new_single_shot();
    ExitCode::from(run_dirsa_projection_with_cache(
        config_path,
        data_dir,
        output_dir,
        job_id,
        reconciliation_mode_override,
        &mut cache,
    ))
}

pub(crate) fn run_dirsa_projection_with_cache(
    config_path: PathBuf,
    data_dir: PathBuf,
    output_dir: PathBuf,
    job_id: Option<String>,
    reconciliation_mode_override: Option<actuarial_math::common::ReconciliationMode>,
    cache: &mut EngineCache,
) -> u8 {
    let total_start = Instant::now();
    let writer = Arc::new(ProgressWriter::new());

    // ── Stage 0: Parse & validate config (shared pipeline) ────────
    let (mut run_config, raw_run_config_json) =
        match super::pipeline::load_and_validate_run_config_with_raw(&config_path) {
            Ok(pair) => pair,
            Err(e) => {
                writer.validation_error(&format!("{e:#}"));
                return 1;
            }
        };
    if let Some(mode) = reconciliation_mode_override {
        run_config.reconciliation_mode = Some(mode);
    }

    // ── Validate DIRSA spec ──────────────────────────────────────
    let dirsa_spec = match run_config.dirsa.clone() {
        Some(spec) => spec,
        None => {
            writer.validation_error(
                "run-dirsa requires the config to include a `dirsa` block with `baseline_curve` and `shocks`",
            );
            return 1;
        }
    };

    if dirsa_spec.shocks.is_empty() {
        writer.validation_error("DIRSA spec must include at least one shock in `shocks`");
        return 1;
    }

    // ── Resolve baseline curve ───────────────────────────────────
    let baseline_curve: Vec<(u32, f64)> = match dirsa_spec.baseline_curve {
        DirsaBaseline::Named(name) => match resolve_named_baseline(&name) {
            Some(curve) => curve,
            None => {
                writer.validation_error(&format!(
                    "Unknown DIRSA baseline preset {:?} (supported: \"treasury_20251231\")",
                    name
                ));
                return 1;
            }
        },
        DirsaBaseline::Inline(pairs) => {
            if pairs.is_empty() {
                writer.validation_error(
                    "DIRSA baseline_curve inline list must contain at least one tenor",
                );
                return 1;
            }
            pairs
        }
    };

    // ── Generate DIRSA scenarios ─────────────────────────────────
    writer.phase(
        "generating_dirsa",
        &format!(
            "Building DIRSA scenario set from {}-tenor baseline + {} shocks",
            baseline_curve.len(),
            dirsa_spec.shocks.len()
        ),
    );

    // Emit a per-shock event so the job log lists every shock by name.
    // This is the demo affordance the user asked for: the run is
    // self-documenting about exactly what was applied.
    for (idx, shock) in dirsa_spec.shocks.iter().enumerate() {
        writer.phase("dirsa_shock", &format!("Scenario {}: {}", idx, shock.label));
    }

    let dirsa_set = DirsaScenarioSet::new(
        baseline_curve,
        dirsa_spec.shocks,
        run_config.projection_months,
    );
    let scenarios: Vec<GeneratedScenario> = dirsa_set.generate();

    writer.phase(
        "generating_dirsa",
        &format!(
            "Generated {} DIRSA scenarios ({} months each)",
            scenarios.len(),
            scenarios.first().map(|s| s.months.len()).unwrap_or(0)
        ),
    );

    // ── Hand off to the shared back half ─────────────────────────
    project_against_scenarios_with_cache(
        scenarios,
        run_config,
        data_dir,
        output_dir,
        job_id,
        writer,
        total_start,
        cache,
        "dirsa",
        &raw_run_config_json,
        None,
        None,
        crate::replay::RecordedInputDependencies::default(),
    )
}

/// Resolve a named DIRSA baseline preset to its tenor pairs.
///
/// Currently supports the static treasury curve from `YieldCurve` in
/// `insurance-core`. Add more presets here as the catalog grows.
fn resolve_named_baseline(name: &str) -> Option<Vec<(u32, f64)>> {
    match name {
        "treasury_20251231" => {
            let curve = YieldCurve::treasury_20251231();
            Some(curve.tenors().to_vec())
        }
        _ => None,
    }
}
