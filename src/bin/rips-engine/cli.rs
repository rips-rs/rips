//! CLI definitions for the rips-engine binary.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "rips-engine",
    about = "RIPS projection engine (machine-consumable)",
    after_help = "\
ENVIRONMENT VARIABLES:
  CLICKHOUSE_URL  ClickHouse HTTP endpoint for projection ledger/tracestore writes
  DB_HOST         PostgreSQL host for database-backed inforce reads (default: localhost)
  DB_PORT         PostgreSQL port (default: 5432)
  DB_NAME         PostgreSQL database name (default: rips)
  DB_USERNAME     PostgreSQL username (default: rips)
  RIPS_DATA_DIR   Base data directory for `--data-dir` when the flag is omitted (default: data)
  RIPS_WORKER_ID  Explicit worker identifier reported by `serve-worker` (falls back to HOSTNAME/COMPUTERNAME)
  RIPS_RUN_ID     Run identifier stamped into panic-hook JSON output
  RIPS_PANIC_DIR  Override directory for `{run_id}_panic.json` (default: output/runs)
  RUST_BACKTRACE  Set to `1` or `full` to include backtraces in panic-hook JSON
  RUST_LOG        Tracing filter directive (default: info)"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Run a projection from a JSON config file.
    Run {
        /// Path to the JSON run configuration file.
        #[arg(long)]
        config: PathBuf,

        /// Base data directory (default: "data").
        #[arg(long, env = "RIPS_DATA_DIR", default_value = "data")]
        data_dir: PathBuf,

        /// Output directory for manifests and results (default: "output").
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Skip writing results (validate and project only).
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Write monthly block results as JSON (can be very large for real inforce).
        /// Omit this flag when ClickHouse is the primary output; the manifest is
        /// always written regardless. When combined with `--dry-run`, skips
        /// ClickHouse writes while still writing the local manifest and monthly JSON.
        #[arg(long, default_value_t = false)]
        write_monthly_json: bool,

        /// Job ID assigned by the Go coordinator (included in progress events).
        #[arg(long)]
        job_id: Option<String>,

        /// Reconciliation execution mode (`inline_invariants` or `full_audit`).
        #[arg(long)]
        reconciliation_mode: Option<actuarial_math::common::ReconciliationMode>,
    },
    /// Run projection across multiple AIRG scenarios.
    RunScenarios {
        /// Path to the JSON run configuration file.
        #[arg(long)]
        config: PathBuf,

        /// Directory containing AIRG CSV scenario output files.
        #[arg(long)]
        scenario_dir: PathBuf,

        /// Base data directory (default: "data").
        #[arg(long, env = "RIPS_DATA_DIR", default_value = "data")]
        data_dir: PathBuf,

        /// Output directory for manifests and results (default: "output").
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Credit spread to apply to AIRG scenarios (annualized).
        #[arg(long, default_value_t = 0.01)]
        credit_spread: f64,

        /// Maximum number of scenarios to load (default: all).
        #[arg(long)]
        max_scenarios: Option<u32>,

        /// Job ID assigned by the Go coordinator.
        #[arg(long)]
        job_id: Option<String>,

        /// Reconciliation execution mode (`inline_invariants` or `full_audit`).
        #[arg(long)]
        reconciliation_mode: Option<actuarial_math::common::ReconciliationMode>,
    },

    /// Run a deterministic DIRSA projection from a JSON config file.
    ///
    /// The config must include a `dirsa` block with `baseline_curve` (named
    /// preset or inline tenor pairs) and a non-empty `shocks` list. One
    /// generated scenario per shock is run through the same ALM pipeline as
    /// `run-scenarios`. See `actuarial-math/src/scenario/dirsa.rs` for the
    /// shock primitive.
    RunDirsa {
        /// Path to the JSON run configuration file.
        #[arg(long)]
        config: PathBuf,

        /// Base data directory (default: "data").
        #[arg(long, env = "RIPS_DATA_DIR", default_value = "data")]
        data_dir: PathBuf,

        /// Output directory for manifests and results (default: "output").
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Job ID assigned by the Go coordinator.
        #[arg(long)]
        job_id: Option<String>,

        /// Reconciliation execution mode (`inline_invariants` or `full_audit`).
        #[arg(long)]
        reconciliation_mode: Option<actuarial_math::common::ReconciliationMode>,
    },

    /// Start a reserve worker HTTP server for distributed computation.
    ServeWorker {
        /// Port to listen on (default: 9090).
        #[arg(long, default_value_t = 9090)]
        port: u16,

        /// Bind address (default: 0.0.0.0).
        #[arg(long, default_value = "0.0.0.0")]
        bind: String,

        /// Run self-test before starting the server.
        /// Tests GPU detection, shader compilation, compute correctness,
        /// and throughput benchmark. Exits with error if any test fails.
        #[arg(long, default_value_t = false)]
        self_test: bool,

        /// Explicitly opt in to hardware GPU execution for stochastic batches
        /// on this worker. Defaults to `false` (deterministic `f64` CPU execution)
        /// so worker compute tier is never silently flipped by host hardware.
        #[arg(long, default_value_t = false)]
        use_gpu: bool,
    },

    /// Report GPU capability as JSON for worker registration.
    ///
    /// Outputs a single JSON line: {"gpu":true,"backend":"Vulkan","device":"NVIDIA GeForce RTX 4070"}
    /// or {"gpu":false} if the gpu feature is disabled or no adapter is found.
    GpuInfo,

    /// Run a persistent JSON-lines job server over stdin/stdout, retaining static
    /// rate tables, assumption bundles, methods, and resolved tables across jobs.
    ServeJobs {
        /// Optional data directory to pre-warm on startup before emitting worker_ready.
        #[arg(long, env = "RIPS_DATA_DIR")]
        data_dir: Option<PathBuf>,
    },

    /// Dump a JSON catalog of all data for the Go server portal.
    Inspect {
        /// Base data directory (default: "data").
        #[arg(long, env = "RIPS_DATA_DIR", default_value = "data")]
        data_dir: PathBuf,

        /// Output directory for run manifests (default: "output").
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,
    },

    /// Preview a scenario-derived blend's distribution against the procured GOES
    /// table (derived-assumptions). Prints the percentile fan + adverse-tail CTE
    /// means per month — an authoring aid to see what a blend implies, especially
    /// in the tail, before committing the weights. Requires a live ClickHouse
    /// connection (from the environment).
    AssumptionsPreview {
        /// Path to a `GoesBlend` JSON file (measure / terms / annualize).
        #[arg(long)]
        blend: PathBuf,

        /// Procured-GOES ClickHouse table to evaluate against.
        #[arg(long)]
        table: String,

        /// Comma-separated projection months (default: a representative fan).
        #[arg(long)]
        months: Option<String>,

        /// Render values in basis points (×10000) instead of decimal.
        #[arg(long, default_value_t = false)]
        bps: bool,
    },

    /// Report engine build provenance (git SHA, dirty flag, build
    /// timestamp, rustc version, target triple, active features).
    ///
    /// With --json, emits a single JSON line in the BuildInfo wire
    /// format consumed by the worker registration payload, run manifests,
    /// and the audit drift-verification page. Without --json, emits a
    /// human-readable multi-line summary.
    ///
    /// Phase 1 of the build-info plan. Designed to be cheap (no data
    /// scan, no DB) so workers can call it on every dispatch as a
    /// sanity check, not just at startup.
    Version {
        /// Emit JSON instead of the human-readable summary. The JSON
        /// shape is the BuildInfo struct's canonical serde format and
        /// is the wire contract for every downstream consumer.
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Verify the MIT clean-room independent reference portfolio against
    /// production calculators (`#644` REF-01..03).
    VerifyReference {
        /// Versioned reference portfolio directory (default: "data/reference/portfolio/v1").
        #[arg(long, default_value = "data/reference/portfolio/v1")]
        portfolio_dir: PathBuf,

        /// Optional prior portfolio directory for methodology-revision delta checks.
        #[arg(long)]
        prior_portfolio_dir: Option<PathBuf>,

        /// Optional `#642` NumericalPolicy TOML override (relaxation prohibited).
        #[arg(long)]
        numerical_policy_file: Option<PathBuf>,

        /// Output directory for verification RunManifest JSON (`<output_dir>/runs/`).
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Execute reference cases via Rayon parallel pool (must match sequential bit-for-bit).
        #[arg(long, default_value_t = false)]
        parallel: bool,

        /// Explicit run identifier for the written manifest (generated UUID if omitted).
        #[arg(long)]
        run_id: Option<String>,
    },

    /// Verify multi-path execution equivalence (`#643` EQV-01..03).
    VerifyEquivalence {
        /// Optional `#642` NumericalPolicy TOML override (relaxation prohibited).
        #[arg(long)]
        numerical_policy_file: Option<PathBuf>,

        /// Optional data directory for cold vs. warm EngineCache verification.
        #[arg(long, env = "RIPS_DATA_DIR")]
        data_dir: Option<PathBuf>,

        /// Output directory for verification RunManifest JSON (`<output_dir>/runs/`).
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Explicit run identifier for the written manifest (generated UUID if omitted).
        #[arg(long)]
        run_id: Option<String>,
    },

    /// Verify contract & zero-coupon invariants across generated policies and regressions (`#645` PROP-01..03).
    VerifyProperty {
        /// Deterministic RNG seed for family contract generation.
        #[arg(long, default_value_t = 20_261_215)]
        seed: u64,

        /// Number of generated contracts/economic paths per family.
        #[arg(long, default_value_t = 8)]
        cases_per_family: usize,

        /// Promoted MIT clean-room TOML regression corpus directory.
        #[arg(long, default_value = "data/property/regressions/v1")]
        regressions_dir: PathBuf,

        /// Optional `#642` NumericalPolicy TOML override (relaxation prohibited).
        #[arg(long, alias = "numerical-policy")]
        numerical_policy_file: Option<PathBuf>,

        /// Output directory for verification RunManifest JSON (`<output_dir>/runs/`).
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Explicit run identifier for the written manifest (generated UUID if omitted).
        #[arg(long)]
        run_id: Option<String>,
    },

    /// Verify metamorphic relations & applicability exclusions across production models (`#647` META-01..03).
    VerifyMetamorphic {
        /// Deterministic RNG seed for policy/scenario permutations.
        #[arg(long, default_value_t = 20_261_215)]
        seed: u64,

        /// Optional `#642` NumericalPolicy TOML override (relaxation prohibited).
        #[arg(long, alias = "numerical-policy")]
        numerical_policy_file: Option<PathBuf>,

        /// Output directory for verification RunManifest JSON (`<output_dir>/runs/`).
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Explicit run identifier for the written manifest (generated UUID if omitted).
        #[arg(long)]
        run_id: Option<String>,
    },

    /// Verify a historical run's pinned bundle and output digests without recalculation (`#646` REP-03).
    VerifyRun {
        /// Run ID whose replay bundle in `<output_dir>/runs/` is verified.
        #[arg(long)]
        run_id: String,

        /// Output directory containing `runs/<run_id>.replay/bundle.json` and `runs/blobs/`.
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Run ID for the verification manifest written to `<output_dir>/runs/`.
        #[arg(long)]
        verify_run_id: Option<String>,

        /// Omit `"replay_verification"` evidence (proves `REP-03` NotEvaluated -> Blocked).
        #[arg(long, default_value_t = false)]
        omit_replay_evidence: bool,
    },

    /// Replay a historical run inside an isolated workspace rebuilt from pinned blobs (`#646` REP-03).
    ReplayRun {
        /// Run ID whose replay bundle in `<output_dir>/runs/` is materialized and replayed.
        #[arg(long)]
        run_id: String,

        /// Source output directory containing `runs/<run_id>.replay/bundle.json` and `runs/blobs/`.
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Isolated destination output directory for the replay manifest (defaults to `--output-dir`).
        #[arg(long)]
        replay_output_dir: Option<PathBuf>,

        /// Explicit run ID for the replay verification manifest.
        #[arg(long)]
        replay_run_id: Option<String>,

        /// Explicitly disclose a hardware/device change so `#642` tolerance comparison governs.
        #[arg(long, default_value_t = false)]
        allow_device_change: bool,

        /// Simulation override for expected device label (defaults to recorded bundle device).
        #[arg(long)]
        expected_device: Option<String>,

        /// Simulation override for observed device label (defaults to inner replay manifest device).
        #[arg(long)]
        observed_device: Option<String>,

        /// Reviewer approving a disclosed hardware/device change.
        #[arg(long)]
        approved_by: Option<String>,

        /// Documented rationale for `--allow-device-change`.
        #[arg(long)]
        device_reason: Option<String>,

        /// Historical `#642` metric ID rule applied under device change.
        #[arg(long)]
        equivalence_metric_id: Option<String>,
    },

    /// Replay a single policy's calculation trace from pinned historical inputs (`#314`, `#646`).
    ReplayTrace {
        /// Historical run ID whose pinned inputs are materialized.
        #[arg(long)]
        run_id: String,

        /// Policy ID to capture formula trace records for (even if un-audited in original run).
        #[arg(long)]
        policy_id: String,

        /// Output directory holding the historical run, replay blobs, and trace JSONL output.
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Optional explicit JSONL path for drained `CalculationRecord`s (defaults to `<output_dir>/runs/<run_id>_trace/policy_<policy_id>.jsonl`).
        #[arg(long)]
        trace_out: Option<PathBuf>,

        /// Explicit run ID for the written verification manifest.
        #[arg(long)]
        replay_run_id: Option<String>,
    },

    /// Manifest-first run comparison, stable-ID diffing, and isolated single-factor driver attribution (`#648` CMP-01..03).
    CompareRuns {
        /// Baseline run ID under `<output_dir>/runs/`.
        #[arg(long)]
        baseline_run_id: String,

        /// Candidate run ID under `<output_dir>/runs/`.
        #[arg(long)]
        candidate_run_id: String,

        /// Output directory holding runs and where comparison artifacts are written.
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Explicit comparison run ID (`<output_dir>/runs/<compare_id>.json` and `<compare_id>_comparison.json`).
        #[arg(long)]
        compare_id: Option<String>,

        /// Claimed single change driver (blocked if confounded across multiple driver categories).
        #[arg(long)]
        claim_driver: Option<String>,

        /// Run a controlled one-factor isolated rerun by swapping only this driver from candidate onto baseline's `#646` bundle.
        #[arg(long)]
        isolate_driver: Option<String>,

        /// Explicit scope/unit alignment (`axis:baseline:candidate:mapping_rule:approved_by`), repeatable.
        #[arg(long)]
        align: Vec<String>,

        /// Baseline scope metadata (`currency:identifier_scheme:weighting:valuation_scope`).
        #[arg(long)]
        baseline_scope: Option<String>,

        /// Candidate scope metadata (`currency:identifier_scheme:weighting:valuation_scope`).
        #[arg(long)]
        candidate_scope: Option<String>,

        /// Optional `#642` NumericalPolicy TOML override (relaxation prohibited).
        #[arg(long)]
        numerical_policy_file: Option<PathBuf>,

        /// Omit `"run_comparison"` evidence (proves `CMP-01..03` NotEvaluated -> Blocked).
        #[arg(long, default_value_t = false)]
        omit_comparison_evidence: bool,
    },

    /// Signed opening-to-closing reserve movement bridge, cumulative stepwise
    /// counterfactual reruns, and pre-netting residual isolation (`#640` MOV-01..03).
    ExplainMovement {
        /// Opening run ID under `<output_dir>/runs/`.
        #[arg(long)]
        opening_run_id: String,

        /// Closing run ID under `<output_dir>/runs/`.
        #[arg(long)]
        closing_run_id: String,

        /// Output directory holding runs and where movement bridge artifacts are written.
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Explicit movement bridge ID (`<output_dir>/runs/<bridge_id>.json` and `<bridge_id>_movement.json`).
        #[arg(long)]
        bridge_id: Option<String>,

        /// Optional `#648` comparison IDs to project and deduplicate into movement legs (repeatable).
        #[arg(long = "compare-id")]
        compare_ids: Vec<String>,

        /// Ordered closing change drivers applied cumulatively from opening `#646` bundle (repeatable).
        #[arg(long = "step-driver")]
        step_drivers: Vec<String>,

        /// Bridge allocation method (`controlled_reruns`, `direct_roll_forward`, `hybrid_rerun_and_roll_forward`).
        #[arg(long)]
        allocation_method: Option<String>,

        /// Interaction allocation convention (`sequential_stepwise`, `shapley_symmetric`, `first_order_with_explicit_interaction`).
        #[arg(long, default_value = "sequential_stepwise")]
        interaction_convention: String,

        /// Population scope descriptor (`full_portfolio`, block, or cohort identifier).
        #[arg(long, default_value = "full_portfolio")]
        population: String,

        /// Explicitly disclosed unmeasured movement driver (`driver:reason`), repeatable.
        #[arg(long = "unmeasured")]
        unmeasured: Vec<String>,

        /// NumericalPolicy metric key governing unexplained residual materiality.
        #[arg(long, default_value = "statutory_reserve")]
        residual_metric_id: String,

        /// Optional explicit residual tolerance override (`>= 0`).
        #[arg(long)]
        residual_tolerance: Option<f64>,

        /// Optional `#642` NumericalPolicy TOML override (relaxation prohibited).
        #[arg(long)]
        numerical_policy_file: Option<PathBuf>,

        /// Omit `"reserve_movement_bridge"` evidence (proves `MOV-01..03` NotEvaluated -> Blocked).
        #[arg(long, default_value_t = false)]
        omit_movement_evidence: bool,
    },

    /// Export immutable run assurance summary, filter control exceptions, probe store
    /// availability, and link corrective reruns (`#649` AUD-01..03).
    ExportAssurance {
        /// Target valuation run ID under `<output_dir>/runs/`.
        #[arg(long)]
        run_id: String,

        /// Output directory holding runs and where assurance artifacts are written.
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Explicit assurance export ID (`<assurance_id>_assurance.json` and `<assurance_id>.json`).
        #[arg(long)]
        assurance_id: Option<String>,

        /// Optional failing original run ID to link immutably as a corrective rerun.
        #[arg(long)]
        link_original_run_id: Option<String>,

        /// Rationale recorded when linking a corrective rerun.
        #[arg(long, default_value = "corrective_rerun")]
        rationale: String,

        /// Simulated unavailable evidence store (`store_kind:reason` or `store_kind:name:reason`), repeatable.
        #[arg(long = "simulate-unavailable-store")]
        simulate_unavailable_stores: Vec<String>,

        /// Filter exceptions by severity (`critical`, `error`, `required_failure`, `missing_evidence`, `warning`).
        #[arg(long)]
        filter_severity: Option<String>,

        /// Filter exceptions by control ID (e.g. `RSV-02`).
        #[arg(long)]
        filter_control: Option<String>,

        /// Filter exceptions by valuation basis (e.g. `statutory`).
        #[arg(long)]
        filter_basis: Option<String>,

        /// Filter exceptions by block ID.
        #[arg(long)]
        filter_block: Option<String>,

        /// Filter exceptions by scenario index.
        #[arg(long)]
        filter_scenario: Option<u32>,

        /// Filter exceptions by contract/policy ID.
        #[arg(long)]
        filter_contract: Option<String>,

        /// Filter exceptions by projection period month.
        #[arg(long)]
        filter_period: Option<u32>,

        /// Omit `"assurance_evidence_summary"` evidence (proves `AUD-01..03` NotEvaluated -> Blocked).
        #[arg(long, default_value_t = false)]
        omit_assurance_evidence: bool,
    },

    /// Verify six-tier operational governance, multi-worker sample invariance,
    /// inline out-of-sample exception capture, evidence retention, and release
    /// performance budgets (`#650` OPS-01..03).
    VerifyOperations {
        /// Explicit operations verification run ID (`<ops_id>_operations.json` and `<ops_id>.json`).
        #[arg(long)]
        ops_id: Option<String>,

        /// Output directory holding runs and where operations artifacts are written.
        #[arg(long, default_value = "output")]
        output_dir: PathBuf,

        /// Deterministic seed shared across worker counts (`OPS-02`).
        #[arg(long, default_value_t = 20_261_219)]
        seed: u64,

        /// Comma-separated worker counts tested for sample invariance (e.g. `1,4`).
        #[arg(long, default_value = "1,4")]
        worker_counts: String,

        /// Deterministic risk-based sample size (`OPS-02`).
        #[arg(long, default_value_t = 8)]
        sample_size: usize,

        /// Small representative benchmark policy count (`OPS-03`).
        #[arg(long, default_value_t = 30)]
        small_policy_count: usize,

        /// Production-scale benchmark policy count (`OPS-03`).
        #[arg(long, default_value_t = 1500)]
        production_policy_count: usize,

        /// Skip signed model release review requirement (disables `OPS-03` release gate).
        #[arg(long, default_value_t = false)]
        skip_release_review: bool,

        /// Omit production-scale benchmark profile (blocks `OPS-03` release review).
        #[arg(long, default_value_t = false)]
        omit_production_benchmark: bool,

        /// Inject simulated evidence write failure (blocks `OPS-02` cleanly).
        #[arg(long, default_value_t = false)]
        simulate_lost_evidence_write: bool,

        /// Disable synthetic out-of-sample exception probe.
        #[arg(long, default_value_t = false)]
        no_out_of_sample_exception: bool,

        /// Maximum allowed elapsed milliseconds budget (`OPS-03`).
        #[arg(long, default_value_t = 10_000)]
        max_elapsed_ms: u64,

        /// Maximum allowed memory MiB budget (`OPS-03`).
        #[arg(long, default_value_t = 512.0)]
        max_memory_mib: f64,

        /// Maximum allowed serialized evidence bytes budget (`OPS-03`).
        #[arg(long, default_value_t = 1_048_576)]
        max_evidence_bytes: u64,

        /// Model release identifier for `ModelReleaseReport` (`OPS-03`).
        #[arg(long, default_value = "rel-2026.12")]
        release_id: String,

        /// Reviewer role recorded on `ModelReleaseReport` (`OPS-03`).
        #[arg(long, default_value = "chief_actuary")]
        reviewer_role: String,

        /// Reviewer actor recorded on `ModelReleaseReport` (`OPS-03`).
        #[arg(long, default_value = "chief@carrier.example")]
        reviewer_actor: String,

        /// Release disposition (`approved`, `approved_with_conditions`, `rejected`, `pending`).
        #[arg(long, default_value = "approved")]
        release_disposition: String,

        /// Release review rationale (`OPS-03`).
        #[arg(
            long,
            default_value = "multi-worker invariance and production benchmarks verified"
        )]
        release_rationale: String,

        /// Omit `"operations_governance_report"` evidence (proves `OPS-01..03` NotEvaluated -> Blocked).
        #[arg(long, default_value_t = false)]
        omit_operations_evidence: bool,
    },

    /// Strictly verify a serialized `RunManifest` JSON file against expected run identity
    /// and canonical Rust control/coverage/sub-report invariants (`#860`, `#861`).
    VerifyManifest {
        /// Path to the `RunManifest` JSON file to verify.
        #[arg(long)]
        manifest: PathBuf,

        /// Expected run ID (UUID) that must match `manifest.run_id`.
        #[arg(long)]
        expected_run_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_worker_defaults_use_gpu_false_and_accepts_opt_in() {
        let default_cli = Cli::try_parse_from(["rips-engine", "serve-worker"]).expect("parse");
        match default_cli.command {
            Commands::ServeWorker { use_gpu, .. } => assert!(!use_gpu),
            _ => panic!("expected ServeWorker"),
        }

        let gpu_cli =
            Cli::try_parse_from(["rips-engine", "serve-worker", "--use-gpu"]).expect("parse");
        match gpu_cli.command {
            Commands::ServeWorker { use_gpu, .. } => assert!(use_gpu),
            _ => panic!("expected ServeWorker"),
        }
    }

    #[test]
    fn verify_reference_parses_defaults_and_flags() {
        let cli = Cli::try_parse_from(["rips-engine", "verify-reference", "--parallel"])
            .expect("parse verify-reference");
        match cli.command {
            Commands::VerifyReference {
                portfolio_dir,
                parallel,
                output_dir,
                ..
            } => {
                assert_eq!(portfolio_dir, PathBuf::from("data/reference/portfolio/v1"));
                assert_eq!(output_dir, PathBuf::from("output"));
                assert!(parallel);
            }
            _ => panic!("expected VerifyReference"),
        }
    }

    #[test]
    fn compare_runs_parses_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "compare-runs",
            "--baseline-run-id",
            "b1",
            "--candidate-run-id",
            "c1",
            "--claim-driver",
            "valuation_rule_edition",
            "--isolate-driver",
            "mortality_assumption",
            "--align",
            "valuation_scope:stat:gaap:fx_map:actuary",
        ])
        .expect("parse compare-runs");
        match cli.command {
            Commands::CompareRuns {
                baseline_run_id,
                candidate_run_id,
                claim_driver,
                isolate_driver,
                align,
                ..
            } => {
                assert_eq!(baseline_run_id, "b1");
                assert_eq!(candidate_run_id, "c1");
                assert_eq!(claim_driver.as_deref(), Some("valuation_rule_edition"));
                assert_eq!(isolate_driver.as_deref(), Some("mortality_assumption"));
                assert_eq!(align.len(), 1);
            }
            _ => panic!("expected CompareRuns"),
        }
    }

    #[test]
    fn verify_equivalence_parses_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "verify-equivalence",
            "--data-dir",
            "data",
            "--run-id",
            "eqv-smoke",
        ])
        .expect("parse verify-equivalence");
        match cli.command {
            Commands::VerifyEquivalence {
                data_dir,
                output_dir,
                run_id,
                ..
            } => {
                assert_eq!(data_dir, Some(PathBuf::from("data")));
                assert_eq!(output_dir, PathBuf::from("output"));
                assert_eq!(run_id.as_deref(), Some("eqv-smoke"));
            }
            _ => panic!("expected VerifyEquivalence"),
        }
    }

    #[test]
    fn verify_property_parses_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "verify-property",
            "--seed",
            "99",
            "--cases-per-family",
            "6",
            "--run-id",
            "prop-smoke",
        ])
        .expect("parse verify-property");
        match cli.command {
            Commands::VerifyProperty {
                seed,
                cases_per_family,
                regressions_dir,
                output_dir,
                run_id,
                ..
            } => {
                assert_eq!(seed, 99);
                assert_eq!(cases_per_family, 6);
                assert_eq!(
                    regressions_dir,
                    PathBuf::from("data/property/regressions/v1")
                );
                assert_eq!(output_dir, PathBuf::from("output"));
                assert_eq!(run_id.as_deref(), Some("prop-smoke"));
            }
            _ => panic!("expected VerifyProperty"),
        }
    }

    #[test]
    fn verify_metamorphic_parses_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "verify-metamorphic",
            "--seed",
            "77",
            "--run-id",
            "meta-smoke",
        ])
        .expect("parse verify-metamorphic");
        match cli.command {
            Commands::VerifyMetamorphic {
                seed,
                output_dir,
                run_id,
                ..
            } => {
                assert_eq!(seed, 77);
                assert_eq!(output_dir, PathBuf::from("output"));
                assert_eq!(run_id.as_deref(), Some("meta-smoke"));
            }
            _ => panic!("expected VerifyMetamorphic"),
        }
    }

    #[test]
    fn verify_run_and_replay_run_parse() {
        let v = Cli::try_parse_from(["rips-engine", "verify-run", "--run-id", "r1"])
            .expect("verify-run");
        assert!(matches!(v.command, Commands::VerifyRun { run_id, .. } if run_id == "r1"));
        let r = Cli::try_parse_from([
            "rips-engine",
            "replay-run",
            "--run-id",
            "r1",
            "--allow-device-change",
        ])
        .expect("replay-run");
        assert!(
            matches!(r.command, Commands::ReplayRun { run_id, allow_device_change: true, .. } if run_id == "r1")
        );
        let t = Cli::try_parse_from([
            "rips-engine",
            "replay-trace",
            "--run-id",
            "r1",
            "--policy-id",
            "101",
        ])
        .expect("replay-trace");
        assert!(
            matches!(t.command, Commands::ReplayTrace { run_id, policy_id, .. } if run_id == "r1" && policy_id == "101")
        );
    }

    #[test]
    fn explain_movement_parses_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "explain-movement",
            "--opening-run-id",
            "open-1",
            "--closing-run-id",
            "close-1",
            "--step-driver",
            "mortality_assumption",
            "--step-driver",
            "projection_dates",
            "--unmeasured",
            "portfolio_transfer:extract_unavailable",
        ])
        .expect("parse explain-movement");
        match cli.command {
            Commands::ExplainMovement {
                opening_run_id,
                closing_run_id,
                output_dir,
                step_drivers,
                unmeasured,
                interaction_convention,
                population,
                residual_metric_id,
                ..
            } => {
                assert_eq!(opening_run_id, "open-1");
                assert_eq!(closing_run_id, "close-1");
                assert_eq!(output_dir, PathBuf::from("output"));
                assert_eq!(
                    step_drivers,
                    vec!["mortality_assumption", "projection_dates"]
                );
                assert_eq!(unmeasured, vec!["portfolio_transfer:extract_unavailable"]);
                assert_eq!(interaction_convention, "sequential_stepwise");
                assert_eq!(population, "full_portfolio");
                assert_eq!(residual_metric_id, "statutory_reserve");
            }
            _ => panic!("expected ExplainMovement"),
        }
    }

    #[test]
    fn export_assurance_parses_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "export-assurance",
            "--run-id",
            "run-42",
            "--filter-control",
            "RSV-02",
            "--filter-contract",
            "P101",
            "--filter-period",
            "4",
            "--simulate-unavailable-store",
            "trace_store:offline",
        ])
        .expect("parse export-assurance");
        match cli.command {
            Commands::ExportAssurance {
                run_id,
                output_dir,
                filter_control,
                filter_contract,
                filter_period,
                simulate_unavailable_stores,
                ..
            } => {
                assert_eq!(run_id, "run-42");
                assert_eq!(output_dir, PathBuf::from("output"));
                assert_eq!(filter_control.as_deref(), Some("RSV-02"));
                assert_eq!(filter_contract.as_deref(), Some("P101"));
                assert_eq!(filter_period, Some(4));
                assert_eq!(simulate_unavailable_stores, vec!["trace_store:offline"]);
            }
            _ => panic!("expected ExportAssurance"),
        }
    }

    #[test]
    fn verify_operations_parses_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "verify-operations",
            "--ops-id",
            "ops-check",
            "--worker-counts",
            "1,4,8",
            "--sample-size",
            "12",
            "--max-evidence-bytes",
            "2048",
            "--omit-production-benchmark",
        ])
        .expect("parse verify-operations");
        match cli.command {
            Commands::VerifyOperations {
                ops_id,
                output_dir,
                worker_counts,
                sample_size,
                max_evidence_bytes,
                omit_production_benchmark,
                ..
            } => {
                assert_eq!(ops_id.as_deref(), Some("ops-check"));
                assert_eq!(output_dir, PathBuf::from("output"));
                assert_eq!(worker_counts, "1,4,8");
                assert_eq!(sample_size, 12);
                assert_eq!(max_evidence_bytes, 2048);
                assert!(omit_production_benchmark);
            }
            _ => panic!("expected VerifyOperations"),
        }
    }

    #[test]
    fn reconciliation_mode_flag_parses_and_rejects_invalid_values() {
        use actuarial_math::common::ReconciliationMode as RM;
        let run = |cmd: &str, needs_sdir: bool, val: &str| {
            let mut a = vec!["rips-engine", cmd, "--config", "c.json"];
            if needs_sdir {
                a.extend(["--scenario-dir", "s"]);
            }
            a.extend(["--reconciliation-mode", val]);
            Cli::try_parse_from(a).ok().and_then(|c| match c.command {
                Commands::Run {
                    reconciliation_mode: m,
                    ..
                }
                | Commands::RunScenarios {
                    reconciliation_mode: m,
                    ..
                }
                | Commands::RunDirsa {
                    reconciliation_mode: m,
                    ..
                } => m,
                _ => panic!("unexpected command"),
            })
        };
        for (cmd, sdir) in [
            ("run", false),
            ("run-scenarios", true),
            ("run-dirsa", false),
        ] {
            assert_eq!(run(cmd, sdir, "full_audit"), Some(RM::FullAudit));
            assert_eq!(
                run(cmd, sdir, "inline_invariants"),
                Some(RM::InlineInvariants)
            );
            assert_eq!(run(cmd, sdir, "bogus"), None);
        }
    }

    #[test]
    fn verify_manifest_parses_required_flags() {
        let cli = Cli::try_parse_from([
            "rips-engine",
            "verify-manifest",
            "--manifest",
            "/tmp/run.json",
            "--expected-run-id",
            "11111111-2222-4333-8444-555555555555",
        ])
        .expect("parse verify-manifest");
        match cli.command {
            Commands::VerifyManifest {
                manifest,
                expected_run_id,
            } => {
                assert_eq!(manifest, PathBuf::from("/tmp/run.json"));
                assert_eq!(expected_run_id, "11111111-2222-4333-8444-555555555555");
            }
            _ => panic!("expected VerifyManifest"),
        }
    }
}
