//! Persistent stdin/stdout JSON-lines job server (`rips-engine serve-jobs`).
//!
//! Keeps one [`EngineCache`] alive across consecutive `run`, `run-scenarios`, and
//! `run-dirsa` invocations sent by a Go `WarmPool`, eliminating per-job reload of
//! rate tables, assumption bundles, method libraries, and resolved prebaked
//! mortality/lapse sets without changing single-shot CLI semantics.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Deserialize;

use rips::engine::ProgressWriter;

use crate::PanicContextGuard;
use crate::engine_cache::EngineCache;

fn default_credit_spread() -> f64 {
    0.01
}

/// Unique single-line marker written to `stderr` immediately before `job_done`
/// on `stdout` so a `WarmPool` coordinator can deterministically wait for the
/// OS stderr pipe to drain every byte belonging to the finished job before
/// detaching the per-job stderr buffer and reusing the worker.
const STDERR_FENCE_PREFIX: &str = "\x1e__RIPS_STDERR_END__:";

/// One job submission line read from `stdin` in `rips-engine serve-jobs`.
#[derive(Debug, Deserialize)]
pub(crate) struct JobRequest {
    pub command: String,
    pub config: PathBuf,
    pub data_dir: PathBuf,
    pub output_dir: PathBuf,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub write_monthly_json: bool,
    #[serde(default)]
    pub scenario_dir: Option<PathBuf>,
    #[serde(default = "default_credit_spread")]
    pub credit_spread: f64,
    #[serde(default)]
    pub max_scenarios: Option<u32>,
    #[serde(default)]
    pub stderr_fence: Option<String>,
}

fn write_control_line(json_line: &str) {
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    let _ = writeln!(handle, "{json_line}");
    let _ = handle.flush();
}

fn emit_stderr_fence(fence: Option<&str>) {
    let stderr = std::io::stderr();
    let mut handle = stderr.lock();
    if let Some(token) = fence
        && !token.is_empty()
    {
        let _ = writeln!(handle, "{STDERR_FENCE_PREFIX}{token}");
    }
    let _ = handle.flush();
}

fn emit_worker_ready() {
    use crate::build_info::{BuildInfo, BuildInfoExt};
    let bi = BuildInfo::current();
    let msg = serde_json::json!({
        "type": "worker_ready",
        "protocol_version": 1,
        "stderr_fence": true,
        "pid": std::process::id(),
        "git_sha": bi.git_sha,
        "build_timestamp": bi.build_timestamp,
    });
    write_control_line(&msg.to_string());
}

fn emit_job_done(job_id: Option<&str>, exit_code: u8, cache_hit: bool) {
    let msg = serde_json::json!({
        "type": "job_done",
        "job_id": job_id,
        "exit_code": exit_code,
        "cache_hit": cache_hit,
    });
    write_control_line(&msg.to_string());
}

pub(crate) fn run_serve_jobs(prewarm_data_dir: Option<PathBuf>) -> ExitCode {
    let mut cache = EngineCache::new();
    if let Some(dir) = prewarm_data_dir.as_ref()
        && dir.exists()
        && let Err(e) = cache.get_or_load(dir)
    {
        tracing::warn!(data_dir = %dir.display(), error = %e, "serve-jobs prewarm failed");
    }

    emit_worker_ready();

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // Clean EOF: parent closed stdin.
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %e, "serve-jobs failed reading stdin");
                return ExitCode::from(2);
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: JobRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let fallback_fence = serde_json::from_str::<serde_json::Value>(trimmed)
                    .ok()
                    .and_then(|v| v.get("stderr_fence")?.as_str().map(str::to_owned));
                let writer = ProgressWriter::new();
                writer.validation_error(&format!("Invalid serve-jobs request JSON: {e}"));
                emit_stderr_fence(fallback_fence.as_deref());
                emit_job_done(None, 1, false);
                continue;
            }
        };

        cache.reset_last_hit();
        let job_id_for_done = req.job_id.clone();
        let stderr_fence = req.stderr_fence.clone();
        let panic_run_id = req.job_id.clone().unwrap_or_default();
        let panic_dir = req.output_dir.join("runs");
        let _panic_guard = PanicContextGuard::enter(panic_run_id, panic_dir);

        let exit_code = match req.command.as_str() {
            "run" => crate::projection::run_projection_with_cache(
                req.config,
                req.data_dir,
                req.output_dir,
                req.dry_run,
                req.write_monthly_json,
                req.job_id,
                None,
                &mut cache,
            ),
            "run-scenarios" => match req.scenario_dir {
                Some(scenario_dir) => crate::scenarios::run_scenario_projection_with_cache(
                    req.config,
                    scenario_dir,
                    req.data_dir,
                    req.output_dir,
                    req.credit_spread,
                    req.max_scenarios,
                    req.job_id,
                    None,
                    &mut cache,
                ),
                None => {
                    let writer = ProgressWriter::new();
                    writer.validation_error("run-scenarios request missing scenario_dir");
                    1
                }
            },
            "run-dirsa" => crate::dirsa::run_dirsa_projection_with_cache(
                req.config,
                req.data_dir,
                req.output_dir,
                req.job_id,
                None,
                &mut cache,
            ),
            other => {
                let writer = ProgressWriter::new();
                writer.validation_error(&format!("Unknown serve-jobs command '{other}'"));
                1
            }
        };

        drop(_panic_guard);
        emit_stderr_fence(stderr_fence.as_deref());
        emit_job_done(job_id_for_done.as_deref(), exit_code, cache.last_hit());
    }

    ExitCode::SUCCESS
}
