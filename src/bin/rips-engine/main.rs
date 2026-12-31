//! rips-engine — Machine-consumable projection engine CLI.
//!
//! Designed for invocation by the Go coordination service (`rips-server`).
//! Reads a JSON config file, runs the ALM projection pipeline, and emits
//! JSON-lines progress events on stdout. Results are written to the output
//! directory as RunManifest + monthly results JSON files.
//!
//! Usage:
//!   rips-engine run --config <path.json> [--data-dir data/] [--output-dir output/]
//!                   [--dry-run] [--job-id <uuid>]
//!
//! Exit codes:
//!   0 — success (run completed, possibly with individual policy failures)
//!   1 — validation error (bad config, missing files, invalid inputs)
//!   2 — runtime error (engine panic, unexpected failure)

mod affinity;
mod alm_setup;
mod assets;
mod assumption_preflight;
mod assumptions_preview;
mod assurance;
mod build_info;
mod cli;
mod compare;
mod contracts;
mod dirsa;
mod endowment_solve;
mod engine_cache;
mod equivalence;
mod fixed_annuity_setup;
mod inspect;
mod job_server;
mod metamorphic;
mod metrics;
mod movement;
mod operations;
mod par_wl_setup;
mod pipeline;
mod product_catalog;
mod projection;
mod property;
mod reference;
mod replay;
mod scenario_clickhouse;
mod scenarios;
mod tracestore_handler;
mod util;
mod valuation_cohorts;
mod verify_manifest;
mod worker;

use std::process::ExitCode;

use clap::Parser;

use cli::{Cli, Commands};

/// Builds the JSON payload for a panic event.
///
/// Returns a compact JSON object string with fields: `run_id`, `occurred_at`,
/// `message`, `location`, and optionally `backtrace` (when non-None).
/// Returns `Err` only when `serde_json::json!` serialization fails, which in
/// practice cannot happen for string-only payloads.
fn build_panic_json(
    run_id: &str,
    occurred_at: &str,
    message: &str,
    location: &str,
    backtrace: Option<&str>,
) -> Result<String, serde_json::Error> {
    let value = match backtrace {
        Some(bt) => serde_json::json!({
            "run_id": run_id,
            "occurred_at": occurred_at,
            "message": message,
            "location": location,
            "backtrace": bt,
        }),
        None => serde_json::json!({
            "run_id": run_id,
            "occurred_at": occurred_at,
            "message": message,
            "location": location,
        }),
    };
    serde_json::to_string(&value)
}

static ACTIVE_PANIC_CONTEXT: std::sync::Mutex<Option<(String, std::path::PathBuf)>> =
    std::sync::Mutex::new(None);

/// Scoped override supplying `(run_id, panic_dir)` to [`install_panic_hook`]
/// while a warm `serve-jobs` job is executing.
pub(crate) struct PanicContextGuard;

impl PanicContextGuard {
    pub(crate) fn enter(run_id: String, panic_dir: std::path::PathBuf) -> Self {
        if let Ok(mut guard) = ACTIVE_PANIC_CONTEXT.lock() {
            *guard = Some((run_id, panic_dir));
        }
        Self
    }
}

impl Drop for PanicContextGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = ACTIVE_PANIC_CONTEXT.lock() {
            *guard = None;
        }
    }
}

/// Installs the Rust panic hook that writes a structured JSON file at panic time.
///
/// The hook fires synchronously on the panicking thread. It uses only
/// `serde_json`, `std::fs`, and `std::time` — no async runtime, no network,
/// no heap allocation beyond what `serde_json::json!` needs.
///
/// File path: `{output_dir}/{run_id}_panic.json`. `output_dir` defaults to
/// `output/runs/` but can be overridden via `RIPS_PANIC_DIR` (used by tests
/// to write to temp directories without touching the working tree).
///
/// When `RIPS_RUN_ID` is absent or empty, the file is named `unknown_panic.json`.
///
/// # REQ references
/// REQ-003 (panic file written synchronously), REQ-004 (handles missing dir),
/// REQ-005 (handles serialization failure), REQ-026 (installed first in main),
/// REQ-027 (unknown run_id → unknown_panic.json), REQ-028 (RIPS_RUN_ID from env).
pub(crate) fn install_panic_hook() {
    // Capture run_id from env before the hook closure is registered.
    // This is the only safe moment to read env vars — inside the hook,
    // the async runtime may have been torn down and global state is fragile.
    let run_id = std::env::var("RIPS_RUN_ID").unwrap_or_default();

    std::panic::set_hook(Box::new(move |info| {
        // Extract human-readable message from the panic payload.
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "(unknown panic payload)".to_string()
        };

        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown".to_string());

        // Build occurred_at using pure arithmetic — no chrono at panic time.
        let occurred_at = {
            use std::time::{SystemTime, UNIX_EPOCH};
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let secs = (millis / 1000) as u64;
            let ms = (millis % 1000) as u32;
            util::format_rfc3339_millis(secs, ms)
        };

        // Optionally capture backtrace when RUST_BACKTRACE=1 or RUST_BACKTRACE=full.
        let backtrace = if should_capture_backtrace(std::env::var("RUST_BACKTRACE").ok().as_deref())
        {
            Some(format!("{:?}", std::backtrace::Backtrace::capture()))
        } else {
            None
        };

        let active_ctx = ACTIVE_PANIC_CONTEXT.try_lock().ok().and_then(|g| g.clone());
        let effective_run_id = active_ctx
            .as_ref()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| run_id.clone());

        let json = build_panic_json(
            &effective_run_id,
            &occurred_at,
            &message,
            &location,
            backtrace.as_deref(),
        )
        .unwrap_or_else(|_| {
            // Serialization failed — write minimal stub so Go still has something.
            format!(
                r#"{{"run_id":"{}","occurred_at":"{}","message":"panic hook serialization failed"}}"#,
                effective_run_id, occurred_at
            )
        });

        // Determine output directory. RIPS_PANIC_DIR overrides everything for
        // unit-test isolation; otherwise use active warm-job panic dir or fallback.
        let dir_str = match std::env::var("RIPS_PANIC_DIR") {
            Ok(env_dir) if !env_dir.is_empty() => env_dir,
            _ => active_ctx
                .as_ref()
                .map(|(_, dir)| dir.to_string_lossy().into_owned())
                .unwrap_or_else(|| "output/runs".to_string()),
        };
        let dir = std::path::Path::new(&dir_str);

        if !dir.exists()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            eprintln!("panic hook: could not create {}: {}", dir.display(), e);
            return;
        }

        let file_name = if effective_run_id.is_empty() {
            "unknown_panic.json".to_string()
        } else {
            format!("{}_panic.json", effective_run_id)
        };

        let path = dir.join(&file_name);
        if let Err(e) = std::fs::write(&path, json.as_bytes()) {
            eprintln!("panic hook: could not write {}: {}", path.display(), e);
        }
    }));
}

fn should_capture_backtrace(rust_backtrace: Option<&str>) -> bool {
    rust_backtrace.is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("full")
    })
}

fn format_gpu_info_json(info: Option<(&str, &str)>) -> String {
    match info {
        Some((backend, device)) => serde_json::json!({
            "gpu": true,
            "backend": backend,
            "device": device,
        })
        .to_string(),
        None => serde_json::json!({ "gpu": false }).to_string(),
    }
}

fn gpu_info() {
    use actuarial_math::gpu::gpu_probe;
    let probed = gpu_probe();
    let pair = probed
        .as_ref()
        .map(|info| (info.backend.as_str(), info.device.as_str()));
    println!("{}", format_gpu_info_json(pair));
}

fn version_command(json: bool) -> ExitCode {
    use build_info::BuildInfoExt;
    let info = build_info::BuildInfo::current();
    if json {
        match serde_json::to_string(&info) {
            Ok(s) => {
                println!("{}", s);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("failed to serialize build info: {}", e);
                ExitCode::from(2)
            }
        }
    } else {
        println!("rips-engine {}", info.version);
        println!(
            "  git:        {}{}",
            info.git_sha,
            if info.git_dirty { " (dirty)" } else { "" }
        );
        println!("  built:      {}", info.build_timestamp);
        println!("  rustc:      {}", info.rustc_version);
        println!("  target:     {}", info.rustc_target);
        if info.features.is_empty() {
            println!("  features:   (none)");
        } else {
            println!("  features:   {}", info.features.join(", "));
        }
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    // Install the panic hook first — before any other initialization — so
    // panics during startup (tracing, CLI parse) are also captured.
    // REQ-026: hook installed as the very first call in main().
    install_panic_hook();

    // Load `.env` (if present) before tracing and CLI dispatch so DB_* /
    // CLICKHOUSE_* / RUST_LOG variables work in standalone CLI invocations.
    dotenvy::dotenv().ok();

    // Initialize tracing to stderr (stdout is reserved for JSON-lines IPC)
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_target(true)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .init();

    {
        use build_info::BuildInfoExt;
        let bi = build_info::BuildInfo::current();
        tracing::info!(
            target: "rips_engine",
            engine_version = %bi.engine_version_key(),
            git_dirty = bi.git_dirty,
            "engine started"
        );
    }

    let cli = Cli::parse();

    match cli.command {
        Commands::Run {
            config,
            data_dir,
            output_dir,
            dry_run,
            write_monthly_json,
            job_id,
            reconciliation_mode,
        } => projection::run_projection(
            config,
            data_dir,
            output_dir,
            dry_run,
            write_monthly_json,
            job_id,
            reconciliation_mode,
        ),
        Commands::RunScenarios {
            config,
            scenario_dir,
            data_dir,
            output_dir,
            credit_spread,
            max_scenarios,
            job_id,
            reconciliation_mode,
        } => scenarios::run_scenario_projection(
            config,
            scenario_dir,
            data_dir,
            output_dir,
            credit_spread,
            max_scenarios,
            job_id,
            reconciliation_mode,
        ),
        Commands::RunDirsa {
            config,
            data_dir,
            output_dir,
            job_id,
            reconciliation_mode,
        } => dirsa::run_dirsa_projection(config, data_dir, output_dir, job_id, reconciliation_mode),
        Commands::GpuInfo => {
            gpu_info();
            ExitCode::SUCCESS
        }
        Commands::ServeJobs { data_dir } => job_server::run_serve_jobs(data_dir),
        Commands::ServeWorker {
            port,
            bind,
            self_test,
            use_gpu,
        } => worker::run_serve_worker(bind, port, self_test, use_gpu),
        Commands::Inspect {
            data_dir,
            output_dir,
        } => inspect::run_inspect(data_dir, output_dir),
        Commands::AssumptionsPreview {
            blend,
            table,
            months,
            bps,
        } => assumptions_preview::run_assumptions_preview(blend, table, months, bps),
        Commands::Version { json } => version_command(json),
        Commands::VerifyReference {
            portfolio_dir,
            prior_portfolio_dir,
            numerical_policy_file,
            output_dir,
            parallel,
            run_id,
        } => reference::run_verify_reference(
            portfolio_dir,
            prior_portfolio_dir,
            numerical_policy_file,
            output_dir,
            parallel,
            run_id,
        ),
        Commands::VerifyEquivalence {
            numerical_policy_file,
            data_dir,
            output_dir,
            run_id,
        } => {
            equivalence::run_verify_equivalence(numerical_policy_file, data_dir, output_dir, run_id)
        }
        Commands::VerifyProperty {
            seed,
            cases_per_family,
            regressions_dir,
            numerical_policy_file,
            output_dir,
            run_id,
        } => property::run_verify_property(
            seed,
            cases_per_family,
            regressions_dir,
            numerical_policy_file,
            output_dir,
            run_id,
        ),
        Commands::VerifyMetamorphic {
            seed,
            numerical_policy_file,
            output_dir,
            run_id,
        } => metamorphic::run_verify_metamorphic(seed, numerical_policy_file, output_dir, run_id),
        Commands::VerifyRun {
            run_id,
            output_dir,
            verify_run_id,
            omit_replay_evidence,
        } => replay::run_verify_run(run_id, output_dir, verify_run_id, omit_replay_evidence),
        Commands::ReplayRun {
            run_id,
            output_dir,
            replay_output_dir,
            replay_run_id,
            allow_device_change,
            expected_device,
            observed_device,
            approved_by,
            device_reason,
            equivalence_metric_id,
        } => replay::run_replay_run(
            run_id,
            output_dir,
            replay_output_dir,
            replay_run_id,
            allow_device_change,
            expected_device,
            observed_device,
            approved_by,
            device_reason,
            equivalence_metric_id,
        ),
        Commands::ReplayTrace {
            run_id,
            policy_id,
            output_dir,
            trace_out,
            replay_run_id,
        } => replay::run_replay_trace(run_id, policy_id, output_dir, trace_out, replay_run_id),
        Commands::CompareRuns {
            baseline_run_id,
            candidate_run_id,
            output_dir,
            compare_id,
            claim_driver,
            isolate_driver,
            align,
            baseline_scope,
            candidate_scope,
            numerical_policy_file,
            omit_comparison_evidence,
        } => compare::run_compare_runs(
            baseline_run_id,
            candidate_run_id,
            output_dir,
            compare_id,
            claim_driver,
            isolate_driver,
            align,
            baseline_scope,
            candidate_scope,
            numerical_policy_file,
            omit_comparison_evidence,
        ),
        Commands::ExplainMovement {
            opening_run_id,
            closing_run_id,
            output_dir,
            bridge_id,
            compare_ids,
            step_drivers,
            allocation_method,
            interaction_convention,
            population,
            unmeasured,
            residual_metric_id,
            residual_tolerance,
            numerical_policy_file,
            omit_movement_evidence,
        } => movement::run_explain_movement(
            opening_run_id,
            closing_run_id,
            output_dir,
            bridge_id,
            compare_ids,
            step_drivers,
            allocation_method,
            interaction_convention,
            population,
            unmeasured,
            residual_metric_id,
            residual_tolerance,
            numerical_policy_file,
            omit_movement_evidence,
        ),
        Commands::ExportAssurance {
            run_id,
            output_dir,
            assurance_id,
            link_original_run_id,
            rationale,
            simulate_unavailable_stores,
            filter_severity,
            filter_control,
            filter_basis,
            filter_block,
            filter_scenario,
            filter_contract,
            filter_period,
            omit_assurance_evidence,
        } => assurance::run_export_assurance(
            run_id,
            output_dir,
            assurance_id,
            link_original_run_id,
            rationale,
            simulate_unavailable_stores,
            filter_severity,
            filter_control,
            filter_basis,
            filter_block,
            filter_scenario,
            filter_contract,
            filter_period,
            omit_assurance_evidence,
        ),
        Commands::VerifyOperations {
            ops_id,
            output_dir,
            seed,
            worker_counts,
            sample_size,
            small_policy_count,
            production_policy_count,
            skip_release_review,
            omit_production_benchmark,
            simulate_lost_evidence_write,
            no_out_of_sample_exception,
            max_elapsed_ms,
            max_memory_mib,
            max_evidence_bytes,
            release_id,
            reviewer_role,
            reviewer_actor,
            release_disposition,
            release_rationale,
            omit_operations_evidence,
        } => operations::run_verify_operations(operations::VerifyOperationsCliArgs {
            ops_id,
            output_dir,
            seed,
            worker_counts,
            sample_size,
            small_policy_count,
            production_policy_count,
            skip_release_review,
            omit_production_benchmark,
            simulate_lost_evidence_write,
            no_out_of_sample_exception,
            max_elapsed_ms,
            max_memory_mib,
            max_evidence_bytes,
            release_id,
            reviewer_role,
            reviewer_actor,
            release_disposition,
            release_rationale,
            omit_operations_evidence,
        }),
        Commands::VerifyManifest {
            manifest,
            expected_run_id,
        } => verify_manifest::run_verify_manifest(manifest, expected_run_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // NOTE ON THREADING: std::env::set_var / remove_var are not thread-safe.
    // These tests manipulate RIPS_PANIC_DIR and RIPS_RUN_ID. Run with:
    //   cargo test -p rips -- --test-threads=1
    // or use the `#[ignore]` annotation and run individually.
    // The project convention (no serial_test crate in the engine binary) means
    // we mark these as sequential-only via explicit documentation; in CI they
    // run in the dedicated single-threaded test binary invocation.

    /// Helper: call the hook in a controlled manner using catch_unwind.
    fn trigger_panic_with_env(run_id: Option<&str>, panic_dir: &str) -> Option<String> {
        // Set env vars for this test.
        // SAFETY: not safe across threads; callers must ensure single-threaded.
        match run_id {
            Some(id) => unsafe { std::env::set_var("RIPS_RUN_ID", id) },
            None => unsafe { std::env::remove_var("RIPS_RUN_ID") },
        }
        unsafe { std::env::set_var("RIPS_PANIC_DIR", panic_dir) };

        // Install the hook fresh for this test.
        install_panic_hook();

        // Trigger a controlled panic that we can catch.
        let _ = std::panic::catch_unwind(|| {
            panic!("test panic for hook");
        });

        // Reset panic hook to default to avoid state bleed.
        let _ = std::panic::take_hook();

        // Determine expected file name.
        let file_name = match run_id {
            Some(id) if !id.is_empty() => format!("{}_panic.json", id),
            _ => "unknown_panic.json".to_string(),
        };
        let path = std::path::Path::new(panic_dir).join(&file_name);
        if path.exists() {
            let content = std::fs::read_to_string(&path).ok();
            let _ = std::fs::remove_file(&path);
            content
        } else {
            None
        }
    }

    #[test]
    #[ignore = "manipulates env vars; run with --test-threads=1"]
    fn test_panic_hook_writes_file_with_expected_fields() {
        let dir = std::env::temp_dir().join("rips_panic_test_fields");
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_str().unwrap();

        let content = trigger_panic_with_env(Some("test-run-id-001"), dir_str)
            .expect("panic file must be written");

        let parsed: serde_json::Value =
            serde_json::from_str(&content).expect("panic file must be valid JSON");

        assert_eq!(parsed["run_id"], "test-run-id-001", "run_id field");
        let occurred_at = parsed["occurred_at"]
            .as_str()
            .expect("occurred_at must be a string");
        assert!(!occurred_at.is_empty(), "occurred_at must be non-empty");
        assert!(
            occurred_at.ends_with('Z'),
            "occurred_at must be UTC: {occurred_at}"
        );
        let message = parsed["message"]
            .as_str()
            .expect("message must be a string");
        assert!(!message.is_empty(), "message must be non-empty");
        let location = parsed["location"]
            .as_str()
            .expect("location must be a string");
        assert!(!location.is_empty(), "location must be non-empty");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "manipulates env vars; run with --test-threads=1"]
    fn test_panic_hook_creates_directory_when_absent() {
        let dir = std::env::temp_dir().join("rips_panic_test_mkdir");
        // Ensure the directory does NOT exist.
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        let dir_str = dir.to_str().unwrap();

        let content = trigger_panic_with_env(Some("test-run-mkdir"), dir_str)
            .expect("panic file must be written even when dir was absent");

        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["run_id"], "test-run-mkdir");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "manipulates env vars; run with --test-threads=1"]
    fn test_panic_hook_unknown_run_id_writes_unknown_file() {
        let dir = std::env::temp_dir().join("rips_panic_test_unknown");
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_str().unwrap();

        // No RIPS_RUN_ID set — expect unknown_panic.json.
        let content =
            trigger_panic_with_env(None, dir_str).expect("unknown_panic.json must be written");

        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        // run_id should be empty string (from unwrap_or_default).
        assert_eq!(parsed["run_id"].as_str().unwrap_or("x"), "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_build_panic_json_without_backtrace() {
        let json = build_panic_json(
            "run-001",
            "2026-05-11T00:00:00.000Z",
            "oops",
            "main.rs:42",
            None,
        )
        .expect("serialization must succeed");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["run_id"], "run-001");
        assert_eq!(v["message"], "oops");
        assert!(v.get("backtrace").is_none(), "backtrace key must be absent");
    }

    #[test]
    fn test_build_panic_json_with_backtrace() {
        let json = build_panic_json(
            "run-002",
            "2026-05-11T00:00:00.000Z",
            "oops2",
            "lib.rs:10",
            Some("frame0\nframe1"),
        )
        .expect("serialization must succeed");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["backtrace"], "frame0\nframe1");
    }

    #[test]
    fn should_capture_backtrace_accepts_1_and_full() {
        assert!(should_capture_backtrace(Some("1")));
        assert!(should_capture_backtrace(Some("full")));
        assert!(should_capture_backtrace(Some("FULL")));
        assert!(!should_capture_backtrace(Some("0")));
        assert!(!should_capture_backtrace(Some("")));
        assert!(!should_capture_backtrace(None));
    }

    #[test]
    fn format_gpu_info_json_escapes_special_characters() {
        let raw = format_gpu_info_json(Some(("Vulkan", r#"NVIDIA "RTX" \ 4070"#)));
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("gpu_info output must be valid JSON");
        assert_eq!(parsed["gpu"], true);
        assert_eq!(parsed["backend"], "Vulkan");
        assert_eq!(parsed["device"], r#"NVIDIA "RTX" \ 4070"#);

        let none_raw = format_gpu_info_json(None);
        let none_parsed: serde_json::Value = serde_json::from_str(&none_raw).unwrap();
        assert_eq!(none_parsed["gpu"], false);
    }
}
