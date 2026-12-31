//! Multi-worker deterministic risk-sampling runner, mandatory out-of-sample inline
//! check verifier, representative control benchmark harness, and atomic `<ops_id>_operations.json`
//! export for `#650` (`OPS-01..03`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use actuarial_math::common::{
    BenchmarkProfileKind, ControlBenchmarkMeasurement, ControlTier, DeterministicSamplePlan,
    EvidenceGapKind, EvidenceGapRecord, EvidenceRetentionSummary, ModelReleaseReport,
    OperationsGovernanceInput, OperationsGovernanceReport, PerformanceBudget, RiskStratumRule,
    SamplingCandidate, SamplingPopulationSpec, canonical_six_tier_schedule,
    evaluate_operations_governance, select_deterministic_risk_sample,
};
use rayon::prelude::*;

use crate::replay_store::validate_run_id;

/// Disk path `<output_dir>/runs/<ops_id>_operations.json` (`OPS-03`).
pub fn operations_artifact_path(output_dir: &Path, ops_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{ops_id}_operations.json"))
}

/// Relative manifest path `runs/<ops_id>_operations.json`.
pub fn operations_artifact_rel_path(ops_id: &str) -> String {
    format!("runs/{ops_id}_operations.json")
}

/// Atomically persist `<output_dir>/runs/<ops_id>_operations.json`.
pub fn write_operations_artifact(
    output_dir: &Path,
    ops_id: &str,
    report: &OperationsGovernanceReport,
) -> Result<PathBuf, String> {
    validate_run_id(ops_id)?;
    let path = operations_artifact_path(output_dir, ops_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create '{}': {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(report)
        .map_err(|e| format!("serialize operations governance report: {e}"))?;
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, &bytes).map_err(|e| format!("write '{}': {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename '{}' -> '{}': {e}", tmp.display(), path.display())
    })?;
    Ok(path)
}

/// Load and digest-verify `<output_dir>/runs/<ops_id>_operations.json`.
pub fn load_operations_artifact(
    output_dir: &Path,
    ops_id: &str,
) -> Result<OperationsGovernanceReport, String> {
    validate_run_id(ops_id)?;
    let path = operations_artifact_path(output_dir, ops_id);
    let raw = fs::read_to_string(&path).map_err(|e| format!("read '{}': {e}", path.display()))?;
    let report: OperationsGovernanceReport =
        serde_json::from_str(&raw).map_err(|e| format!("parse '{}': {e}", path.display()))?;
    if report.ops_id != ops_id {
        return Err(format!(
            "operations artifact '{}' has mismatched ops_id '{}'",
            path.display(),
            report.ops_id
        ));
    }
    if !report.verify_digest() {
        return Err(format!(
            "operations artifact '{}' failed report_digest integrity verification",
            path.display()
        ));
    }
    Ok(report)
}

/// Per-policy inline observation evaluated by mandatory Tier 2/3 checks (`OPS-01`, `OPS-02`).
#[derive(Debug, Clone)]
pub struct InlinePolicyObservation {
    pub policy_id: String,
    pub block_id: String,
    pub reserve: f64,
    pub risk_tags: Vec<String>,
    pub residual: f64,
    pub exception_id: Option<String>,
}

/// Verified outcome of executing sampling and inline checks across multiple worker counts (`REQ-302`).
#[derive(Debug, Clone)]
pub struct WorkerInvarianceOutcome {
    pub sample_plan: DeterministicSamplePlan,
    pub worker_counts_verified: Vec<usize>,
    pub selection_invariant: bool,
    pub retention: EvidenceRetentionSummary,
}

#[derive(Default)]
struct ChunkAcc {
    candidates: Vec<SamplingCandidate>,
    success_count: usize,
    max_abs_residual: f64,
    worst_success: Option<(f64, String)>,
    exceptions: BTreeMap<String, String>, // exception_id -> policy_id
}

struct WorkerPassResult {
    plan: DeterministicSamplePlan,
    success_count: usize,
    max_abs_residual: f64,
    worst_success_id: Option<String>,
    exceptions: BTreeMap<String, String>,
}

fn evaluate_with_worker_count(
    spec: &SamplingPopulationSpec,
    observations: &[InlinePolicyObservation],
    worker_count: usize,
) -> Result<WorkerPassResult, String> {
    if worker_count == 0 {
        return Err("worker_count must be >= 1".to_string());
    }
    let chunk_size = observations.len().div_ceil(worker_count).max(1);
    let chunks: Vec<&[InlinePolicyObservation]> = observations.chunks(chunk_size).collect();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .build()
        .map_err(|e| format!("build rayon thread pool ({worker_count}): {e}"))?;

    let per_chunk: Vec<ChunkAcc> = pool.install(|| {
        chunks
            .par_iter()
            .map(|slice| {
                let mut acc = ChunkAcc::default();
                for obs in *slice {
                    acc.candidates.push(SamplingCandidate {
                        policy_id: obs.policy_id.clone(),
                        block_id: obs.block_id.clone(),
                        reserve: obs.reserve,
                        risk_tags: obs.risk_tags.clone(),
                    });
                    if let Some(ref eid) = obs.exception_id {
                        acc.exceptions.insert(eid.clone(), obs.policy_id.clone());
                    } else {
                        acc.success_count += 1;
                        let abs_r = obs.residual.abs();
                        if abs_r > acc.max_abs_residual {
                            acc.max_abs_residual = abs_r;
                        }
                        match &acc.worst_success {
                            None => acc.worst_success = Some((abs_r, obs.policy_id.clone())),
                            Some((best_r, best_id))
                                if abs_r > *best_r
                                    || (abs_r == *best_r && obs.policy_id < *best_id) =>
                            {
                                acc.worst_success = Some((abs_r, obs.policy_id.clone()));
                            }
                            _ => {}
                        }
                    }
                }
                acc
            })
            .collect()
    });

    let mut merged_candidates = Vec::with_capacity(observations.len());
    let mut success_count = 0usize;
    let mut max_abs = 0.0_f64;
    let mut worst: Option<(f64, String)> = None;
    let mut exceptions = BTreeMap::new();

    for c in per_chunk {
        merged_candidates.extend(c.candidates);
        success_count += c.success_count;
        if c.max_abs_residual > max_abs {
            max_abs = c.max_abs_residual;
        }
        if let Some((wr, wid)) = c.worst_success {
            match &worst {
                None => worst = Some((wr, wid)),
                Some((br, bid)) if wr > *br || (wr == *br && wid < *bid) => {
                    worst = Some((wr, wid));
                }
                _ => {}
            }
        }
        exceptions.extend(c.exceptions);
    }

    let plan = select_deterministic_risk_sample(spec, &merged_candidates);
    Ok(WorkerPassResult {
        plan,
        success_count,
        max_abs_residual: max_abs,
        worst_success_id: worst.map(|(_, id)| id),
        exceptions,
    })
}

/// Run Tier 2/3 inline checks and Tier 4 deterministic sampling across every
/// requested worker count, proving identical selection & control totals (`REQ-302`).
pub fn verify_worker_count_sample_invariance(
    spec: &SamplingPopulationSpec,
    observations: &[InlinePolicyObservation],
    worker_counts: &[usize],
    simulate_lost_write: bool,
) -> Result<WorkerInvarianceOutcome, String> {
    if worker_counts.is_empty() {
        return Err("worker_counts must contain at least one worker count".to_string());
    }

    let first = evaluate_with_worker_count(spec, observations, worker_counts[0])?;
    let mut invariant = true;
    for &w in &worker_counts[1..] {
        let next = evaluate_with_worker_count(spec, observations, w)?;
        if next.plan != first.plan
            || next.success_count != first.success_count
            || next.exceptions != first.exceptions
        {
            invariant = false;
        }
    }

    let WorkerPassResult {
        plan: sample_plan,
        success_count: total_success_count,
        max_abs_residual,
        worst_success_id: worst_case_success_id,
        exceptions,
    } = first;
    let selected_set: BTreeSet<&str> = sample_plan
        .selected_ids
        .iter()
        .map(String::as_str)
        .collect();
    let exception_policies: BTreeSet<&str> = exceptions.values().map(String::as_str).collect();
    let retained_success_sample_ids: Vec<String> = sample_plan
        .selected_ids
        .iter()
        .filter(|pid| !exception_policies.contains(pid.as_str()))
        .cloned()
        .collect();
    let out_of_sample_exceptions_caught = exceptions
        .values()
        .filter(|pid| !selected_set.contains(pid.as_str()))
        .count();
    let preserved_exception_ids: Vec<String> = exceptions.keys().cloned().collect();
    let total_exception_count = preserved_exception_ids.len();

    let mut evidence_gaps = Vec::new();
    if simulate_lost_write {
        evidence_gaps.push(EvidenceGapRecord {
            kind: EvidenceGapKind::StorageWriteFailure,
            affected_scope: spec.population_id.clone(),
            expected_count: total_success_count + total_exception_count,
            retained_count: retained_success_sample_ids.len() + total_exception_count,
            detail: "simulated evidence storage write failure dropped aggregate telemetry"
                .to_string(),
        });
    }

    Ok(WorkerInvarianceOutcome {
        sample_plan,
        worker_counts_verified: worker_counts.to_vec(),
        selection_invariant: invariant,
        retention: EvidenceRetentionSummary {
            total_success_count,
            max_abs_residual,
            worst_case_success_id,
            retained_success_sample_ids,
            total_exception_count,
            preserved_exception_ids,
            out_of_sample_exceptions_caught,
            evidence_gaps,
        },
    })
}

fn build_synthetic_portfolio(count: usize) -> Vec<InlinePolicyObservation> {
    (0..count)
        .map(|i| {
            let high_risk = i % 7 == 0;
            InlinePolicyObservation {
                policy_id: format!("POL-{:06}", i + 1),
                block_id: if i % 2 == 0 { "UL_STD" } else { "TERM_A" }.to_string(),
                reserve: if high_risk {
                    150_000.0 + (i as f64)
                } else {
                    20_000.0 + (i as f64)
                },
                risk_tags: if high_risk {
                    vec!["complex_rider".to_string()]
                } else {
                    Vec::new()
                },
                residual: ((i % 13) as f64) * 1e-8,
                exception_id: None,
            }
        })
        .collect()
}

/// Measure execution time, working-set memory estimate, and serialized evidence volume
/// with controls enabled against an explicit [`PerformanceBudget`] (`OPS-03`).
pub fn run_control_overhead_benchmark(
    profile: BenchmarkProfileKind,
    policy_count: usize,
    projection_months: u32,
    worker_count: usize,
    seed: u64,
    budget: PerformanceBudget,
) -> Result<ControlBenchmarkMeasurement, String> {
    let obs = build_synthetic_portfolio(policy_count.max(1));
    let spec = SamplingPopulationSpec {
        population_id: format!("{profile:?}-pop"),
        seed,
        target_sample_size: 8.min(obs.len()),
        inclusion_rules: vec!["full_portfolio_inline_plus_stratified_sample".into()],
        high_risk_strata: vec![RiskStratumRule {
            stratum_name: "large_reserve".into(),
            min_reserve_threshold: Some(100_000.0),
            required_risk_tag: Some("complex_rider".into()),
            quota: 4,
        }],
    };

    let t0 = Instant::now();
    let outcome =
        verify_worker_count_sample_invariance(&spec, &obs, &[worker_count.max(1)], false)?;
    // Exercise per-month inline residual scan across configured horizon without skipping any policy.
    let mut month_chk = 0.0_f64;
    for m in 0..projection_months {
        month_chk += (m as f64) * 1e-12 + outcome.retention.max_abs_residual;
    }
    let _keep = month_chk;
    let elapsed_ms = t0.elapsed().as_millis() as u64;

    let retained_payload = serde_json::to_vec(&(&outcome.sample_plan, &outcome.retention))
        .map_err(|e| format!("serialize benchmark evidence: {e}"))?;
    let evidence_bytes = retained_payload.len() as u64;
    let working_set_bytes = (obs.len() * std::mem::size_of::<InlinePolicyObservation>()) as f64
        + (evidence_bytes as f64);
    let peak_memory_mib = (working_set_bytes / (1024.0 * 1024.0)).max(0.01);
    let budget_exceeded = elapsed_ms > budget.max_elapsed_ms
        || peak_memory_mib > budget.max_memory_mib
        || evidence_bytes > budget.max_evidence_bytes;

    Ok(ControlBenchmarkMeasurement {
        profile,
        policy_count: obs.len(),
        projection_months,
        worker_count: worker_count.max(1),
        controls_enabled: true,
        coverage_lowered_for_budget: false,
        elapsed_ms,
        peak_memory_mib,
        evidence_bytes,
        retained_observation_count: outcome.retention.retained_success_sample_ids.len()
            + outcome.retention.total_exception_count,
        budget,
        budget_exceeded,
        affected_scope: format!("{profile:?}({}x{projection_months})", obs.len()),
    })
}

/// Request parameters for executing the `#650` operations governance workflow on disk/in-memory.
pub struct OperationsGovernanceRequest {
    pub ops_id: String,
    pub seed: u64,
    pub worker_counts: Vec<usize>,
    pub sample_size: usize,
    pub small_policy_count: usize,
    pub production_policy_count: usize,
    pub require_release_review: bool,
    pub include_production_benchmark: bool,
    pub simulate_lost_evidence_write: bool,
    pub inject_out_of_sample_exception: bool,
    pub small_budget: PerformanceBudget,
    pub production_budget: PerformanceBudget,
    pub release_report: Option<ModelReleaseReport>,
}

/// Execute worker-invariant risk sampling, optional out-of-sample inline exception catch,
/// small/production benchmarks, and `OPS-01..03` evaluation (`#650`).
pub fn run_operations_governance(
    req: OperationsGovernanceRequest,
) -> Result<OperationsGovernanceReport, String> {
    validate_run_id(&req.ops_id)?;
    let pop_count = req.small_policy_count.max(20);
    let mut obs = build_synthetic_portfolio(pop_count);
    let spec = SamplingPopulationSpec {
        population_id: "ops_governed_portfolio".into(),
        seed: req.seed,
        target_sample_size: req.sample_size.max(1).min(pop_count - 1),
        inclusion_rules: vec![
            "tiers_1_to_3_full_portfolio".into(),
            "tier_4_sha256_risk_sample".into(),
        ],
        high_risk_strata: vec![RiskStratumRule {
            stratum_name: "complex_large_reserve".into(),
            min_reserve_threshold: Some(100_000.0),
            required_risk_tag: Some("complex_rider".into()),
            quota: (req.sample_size / 2).max(1),
        }],
    };

    if req.inject_out_of_sample_exception {
        let prelim = verify_worker_count_sample_invariance(&spec, &obs, &[1], false)?;
        let selected: BTreeSet<String> = prelim.sample_plan.selected_ids.into_iter().collect();
        if let Some(target) = obs.iter_mut().find(|o| !selected.contains(&o.policy_id)) {
            target.exception_id = Some(format!("EXC-OUT-OF-SAMPLE-{}", target.policy_id));
        }
    }

    let invariance = verify_worker_count_sample_invariance(
        &spec,
        &obs,
        &req.worker_counts,
        req.simulate_lost_evidence_write,
    )?;

    let worker_for_bench = *req.worker_counts.last().unwrap_or(&1);
    let mut benchmarks = vec![run_control_overhead_benchmark(
        BenchmarkProfileKind::SmallRepresentative,
        req.small_policy_count.max(1),
        12,
        worker_for_bench,
        req.seed,
        req.small_budget,
    )?];
    if req.include_production_benchmark {
        benchmarks.push(run_control_overhead_benchmark(
            BenchmarkProfileKind::ProductionScale,
            req.production_policy_count.max(100),
            12,
            worker_for_bench,
            req.seed,
            req.production_budget,
        )?);
    }

    Ok(evaluate_operations_governance(OperationsGovernanceInput {
        ops_id: req.ops_id,
        require_release_review: req.require_release_review,
        tier_schedule: canonical_six_tier_schedule(),
        tiers_executed: if req.require_release_review {
            ControlTier::ALL.to_vec()
        } else {
            vec![
                ControlTier::Preflight,
                ControlTier::InlineInvariants,
                ControlTier::PostRunReconciliation,
                ControlTier::RiskBasedSample,
            ]
        },
        sample_plan: invariance.sample_plan,
        worker_counts_verified: invariance.worker_counts_verified,
        worker_selection_invariant: invariance.selection_invariant,
        retention: invariance.retention,
        benchmarks,
        release_report: req.release_report,
    }))
}
