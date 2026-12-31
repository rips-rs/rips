//! Disk assembler, evidence-store health probe, append-only corrective rerun
//! link ledger, and `<id>_assurance.json` persistence for `#649` (`AUD-01..03`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use actuarial_math::common::{
    AssuranceEvidenceSummary, AssuranceExceptionRecord, AssuranceExceptionSeverity,
    AssuranceSummaryInput, ControlFamily, ControlOutcome, CorrectiveRerunLink, EvidenceStoreKind,
    EvidenceStoreStatus, RunManifest, StoreAvailability, evaluate_assurance_summary, sha256_hex,
};

use crate::replay_store::{load_replay_bundle, validate_run_id};
use crate::run_comparison::run_manifest_path;

/// Disk path `<output_dir>/runs/<assurance_id>_assurance.json` (`AUD-03`).
pub fn assurance_artifact_path(output_dir: &Path, assurance_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{assurance_id}_assurance.json"))
}

/// Relative manifest/JSON path `runs/<assurance_id>_assurance.json`.
pub fn assurance_artifact_rel_path(assurance_id: &str) -> String {
    format!("runs/{assurance_id}_assurance.json")
}

/// Disk path `<output_dir>/runs/<run_id>_assurance_links.json` (append-only corrective rerun ledger).
pub fn assurance_links_path(output_dir: &Path, run_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{run_id}_assurance_links.json"))
}

fn atomic_write_json(path: &Path, payload: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create '{}': {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, payload).map_err(|e| format!("write '{}': {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename '{}' -> '{}': {e}", tmp.display(), path.display())
    })
}

/// Atomically persist `<output_dir>/runs/<assurance_id>_assurance.json` (`AUD-03`).
pub fn write_assurance_artifact(
    output_dir: &Path,
    assurance_id: &str,
    summary: &AssuranceEvidenceSummary,
) -> Result<PathBuf, String> {
    validate_run_id(assurance_id)?;
    let path = assurance_artifact_path(output_dir, assurance_id);
    let bytes = serde_json::to_vec_pretty(summary)
        .map_err(|e| format!("serialize assurance summary: {e}"))?;
    atomic_write_json(&path, &bytes)?;
    Ok(path)
}

/// Load and digest-verify `<output_dir>/runs/<assurance_id>_assurance.json`.
pub fn load_assurance_artifact(
    output_dir: &Path,
    assurance_id: &str,
) -> Result<AssuranceEvidenceSummary, String> {
    validate_run_id(assurance_id)?;
    let path = assurance_artifact_path(output_dir, assurance_id);
    let raw = fs::read_to_string(&path).map_err(|e| format!("read '{}': {e}", path.display()))?;
    let summary: AssuranceEvidenceSummary =
        serde_json::from_str(&raw).map_err(|e| format!("parse '{}': {e}", path.display()))?;
    if summary.assurance_id != assurance_id {
        return Err(format!(
            "assurance file '{}' has mismatched assurance_id '{}'",
            path.display(),
            summary.assurance_id
        ));
    }
    if !summary.verify_digest() {
        return Err(format!(
            "assurance file '{}' failed summary_digest integrity verification",
            path.display()
        ));
    }
    Ok(summary)
}

/// Load append-only corrective rerun links recorded for `run_id`.
pub fn load_corrective_links(
    output_dir: &Path,
    run_id: &str,
) -> Result<Vec<CorrectiveRerunLink>, String> {
    validate_run_id(run_id)?;
    let path = assurance_links_path(output_dir, run_id);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("read '{}': {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse '{}': {e}", path.display()))
}

fn append_unique_link(
    output_dir: &Path,
    run_id: &str,
    link: &CorrectiveRerunLink,
) -> Result<Vec<CorrectiveRerunLink>, String> {
    let mut existing = load_corrective_links(output_dir, run_id)?;
    if !existing.iter().any(|l| {
        l.original_run_id == link.original_run_id && l.corrective_run_id == link.corrective_run_id
    }) {
        existing.push(link.clone());
        let path = assurance_links_path(output_dir, run_id);
        let bytes = serde_json::to_vec_pretty(&existing)
            .map_err(|e| format!("serialize corrective links: {e}"))?;
        atomic_write_json(&path, &bytes)?;
    }
    Ok(existing)
}

/// Record a bidirectional append-only corrective rerun link without modifying
/// either `<original_run_id>.json` or `<corrective_run_id>.json` (`AUD-03`, `REQ-301`).
pub fn link_corrective_rerun_on_disk(
    output_dir: &Path,
    link: CorrectiveRerunLink,
) -> Result<Vec<CorrectiveRerunLink>, String> {
    validate_run_id(&link.original_run_id)?;
    validate_run_id(&link.corrective_run_id)?;
    if link.original_run_id == link.corrective_run_id {
        return Err("original_run_id and corrective_run_id must be distinct".to_string());
    }
    if link.rationale.trim().is_empty() {
        return Err("corrective rerun link rationale must be non-empty".to_string());
    }
    for id in [&link.original_run_id, &link.corrective_run_id] {
        let p = run_manifest_path(output_dir, id);
        if !p.is_file() {
            return Err(format!(
                "linked RunManifest '{}' does not exist",
                p.display()
            ));
        }
    }
    let orig_links = append_unique_link(output_dir, &link.original_run_id, &link)?;
    let _ = append_unique_link(output_dir, &link.corrective_run_id, &link)?;
    Ok(orig_links)
}

/// Extract per-family observation counts from populated `RunManifest` sub-reports (`AUD-01`).
pub fn extract_manifest_family_observations(
    manifest: &RunManifest,
) -> BTreeMap<ControlFamily, usize> {
    let mut obs = BTreeMap::new();
    if let Some(ref rsv) = manifest.reserve_coverage_verification {
        obs.insert(
            ControlFamily::Rsv,
            rsv.expected_units_checked
                .max(rsv.produced_observations_checked),
        );
    }
    if let Some(ref pop) = manifest.population_verification {
        obs.insert(
            ControlFamily::Pop,
            pop.block_months.len().max(pop.exceptions.len()),
        );
    }
    if let Some(ref av) = manifest.contract_value_verification {
        obs.insert(
            ControlFamily::Av,
            av.policy_month_count.max(av.applicable_policies_checked),
        );
    }
    if let Some(ref rei) = manifest.reinsurance_verification {
        obs.insert(ControlFamily::Rei, rei.observations_checked);
    }
    if let Some(ref ast) = manifest.asset_verification {
        obs.insert(
            ControlFamily::Ast,
            ast.holdings_checked.max(ast.block_months_checked),
        );
    }
    if let Some(ref acc) = manifest.accounting_verification {
        obs.insert(
            ControlFamily::Acc,
            acc.expected_postable_events
                + acc.expected_non_posting_events
                + acc.rollforwards_checked,
        );
    }
    if let Some(ref rf) = manifest.reference_verification {
        obs.insert(ControlFamily::Ref, rf.cases_evaluated);
    }
    if let Some(ref eqv) = manifest.execution_equivalence {
        obs.insert(ControlFamily::Eqv, eqv.routes.len());
    }
    if let Some(ref mov) = manifest.reserve_movement_bridge {
        obs.insert(ControlFamily::Mov, mov.scopes.len());
    }
    obs
}

fn replay_ref_for_policy(manifest: &RunManifest, policy_id: Option<&str>) -> Option<String> {
    let base = manifest
        .replay_provenance
        .as_ref()
        .map(|p| {
            format!(
                "{}:bundle={}",
                manifest.run_id,
                &p.bundle_digest[..p.bundle_digest.len().min(12)]
            )
        })
        .unwrap_or_else(|| manifest.run_id.clone());
    match policy_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pid) => Some(format!("{base}:policy={pid}")),
        None => Some(base),
    }
}

fn signed_diff(expected: Option<f64>, actual: Option<f64>) -> Option<f64> {
    match (expected, actual) {
        (Some(e), Some(a)) if e.is_finite() && a.is_finite() => Some(a - e),
        _ => None,
    }
}

/// Extract normalized multi-axis exceptions from every verification ledger on `RunManifest` (`AUD-02`).
pub fn extract_manifest_exceptions(manifest: &RunManifest) -> Vec<AssuranceExceptionRecord> {
    let mut out = Vec::new();
    let mut covered_controls: BTreeSet<String> = BTreeSet::new();

    if let Some(ref rsv) = manifest.reserve_coverage_verification {
        for (i, e) in rsv.exceptions.iter().enumerate() {
            let cid = match e.kind {
                actuarial_math::common::ReserveCoverageExceptionKind::MissingBasis
                | actuarial_math::common::ReserveCoverageExceptionKind::InvalidInventoryRule => {
                    "RSV-01"
                }
                _ => "RSV-02",
            };
            covered_controls.insert(cid.to_string());
            let pid = (!e.policy_id.trim().is_empty()).then(|| e.policy_id.clone());
            out.push(AssuranceExceptionRecord {
                exception_id: format!("rsv-{i:04}"),
                family: ControlFamily::Rsv,
                control_id: cid.to_string(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: format!("reserve_coverage::{:?}", e.kind),
                message: e.reason.clone(),
                basis: (!e.basis.trim().is_empty()).then(|| e.basis.clone()),
                block_id: (!e.block_id.trim().is_empty()).then(|| e.block_id.clone()),
                scenario_index: Some(e.scenario_id as u32),
                policy_id: pid.clone(),
                period_month: Some(e.month),
                expected: e.expected,
                actual: e.actual,
                signed_difference: signed_diff(e.expected, e.actual),
                abs_difference: e.abs_diff,
                tolerance: None,
                source_evidence: "reserve_coverage_verification".to_string(),
                replay_reference: replay_ref_for_policy(manifest, pid.as_deref()),
            });
        }
    }

    if let Some(ref pop) = manifest.population_verification {
        for (i, e) in pop.exceptions.iter().enumerate() {
            covered_controls.insert(e.control_id.clone());
            out.push(AssuranceExceptionRecord {
                exception_id: format!("pop-{i:04}"),
                family: ControlFamily::Pop,
                control_id: e.control_id.clone(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: format!("population::{:?}", e.kind),
                message: e.detail.clone(),
                basis: None,
                block_id: Some(e.block_id.clone()),
                scenario_index: Some(e.scenario_id as u32),
                policy_id: e.policy_id.clone(),
                period_month: Some(e.month),
                expected: e.expected,
                actual: e.observed,
                signed_difference: signed_diff(e.expected, e.observed),
                abs_difference: Some(e.abs_residual),
                tolerance: None,
                source_evidence: "population_verification".to_string(),
                replay_reference: replay_ref_for_policy(manifest, e.policy_id.as_deref()),
            });
        }
    }

    if let Some(ref av) = manifest.contract_value_verification {
        for (i, e) in av.exceptions.iter().enumerate() {
            covered_controls.insert("AV-01".to_string());
            let pid = (!e.policy_id.trim().is_empty()).then(|| e.policy_id.clone());
            out.push(AssuranceExceptionRecord {
                exception_id: format!("av-{i:04}"),
                family: ControlFamily::Av,
                control_id: "AV-01".to_string(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: format!("contract_value::{:?}", e.kind),
                message: e.reason.clone(),
                basis: None,
                block_id: Some(e.block_id.clone()),
                scenario_index: Some(e.scenario_id as u32),
                policy_id: pid.clone(),
                period_month: Some(e.month),
                expected: e.expected,
                actual: e.actual,
                signed_difference: signed_diff(e.expected, e.actual),
                abs_difference: e.abs_diff,
                tolerance: None,
                source_evidence: "contract_value_verification".to_string(),
                replay_reference: replay_ref_for_policy(manifest, pid.as_deref()),
            });
        }
    }

    if let Some(ref rei) = manifest.reinsurance_verification {
        for (i, e) in rei.exceptions.iter().enumerate() {
            covered_controls.insert("REI-01".to_string());
            let pid = (!e.policy_id.trim().is_empty()).then(|| e.policy_id.clone());
            out.push(AssuranceExceptionRecord {
                exception_id: format!("rei-{i:04}"),
                family: ControlFamily::Rei,
                control_id: "REI-01".to_string(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: format!("reinsurance::{:?}", e.kind),
                message: e.reason.clone(),
                basis: None,
                block_id: Some(e.block_id.clone()),
                scenario_index: Some(e.scenario_id as u32),
                policy_id: pid.clone(),
                period_month: Some(e.month),
                expected: e.expected,
                actual: e.actual,
                signed_difference: signed_diff(e.expected, e.actual),
                abs_difference: e.abs_diff,
                tolerance: None,
                source_evidence: "reinsurance_verification".to_string(),
                replay_reference: replay_ref_for_policy(manifest, pid.as_deref()),
            });
        }
    }

    if let Some(ref ast) = manifest.asset_verification {
        for (i, e) in ast.exceptions.iter().enumerate() {
            covered_controls.insert("AST-01".to_string());
            out.push(AssuranceExceptionRecord {
                exception_id: format!("ast-{i:04}"),
                family: ControlFamily::Ast,
                control_id: "AST-01".to_string(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: format!("asset::{:?}", e.kind),
                message: e.reason.clone(),
                basis: None,
                block_id: Some(e.block_id.clone()),
                scenario_index: Some(e.scenario_id as u32),
                policy_id: None,
                period_month: Some(e.month),
                expected: e.expected,
                actual: e.actual,
                signed_difference: signed_diff(e.expected, e.actual),
                abs_difference: e.abs_diff,
                tolerance: None,
                source_evidence: "asset_verification".to_string(),
                replay_reference: replay_ref_for_policy(manifest, None),
            });
        }
    }

    if let Some(ref acc) = manifest.accounting_verification {
        let scale = 10f64.powi(acc.minor_unit_scale as i32);
        for (i, e) in acc.exceptions.iter().enumerate() {
            covered_controls.insert(e.control_id.clone());
            let exp = e.expected_minor.map(|m| m as f64 / scale);
            let act = e.actual_minor.map(|m| m as f64 / scale);
            let sd = signed_diff(exp, act);
            out.push(AssuranceExceptionRecord {
                exception_id: format!("acc-{i:04}"),
                family: ControlFamily::Acc,
                control_id: e.control_id.clone(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: format!("accounting::{:?}", e.kind),
                message: e.detail.clone(),
                basis: e.basis.map(|b| format!("{b:?}").to_ascii_lowercase()),
                block_id: Some(e.block_id.clone()),
                scenario_index: Some(e.scenario_id as u32),
                policy_id: None,
                period_month: Some(e.month),
                expected: exp,
                actual: act,
                signed_difference: sd,
                abs_difference: sd.map(f64::abs),
                tolerance: None,
                source_evidence: "accounting_verification".to_string(),
                replay_reference: replay_ref_for_policy(manifest, None),
            });
        }
    }

    if let Some(ref cr) = manifest.control_report {
        for (i, ev) in cr.evaluations.iter().enumerate() {
            if covered_controls.contains(&ev.control_id) {
                continue;
            }
            let (sev, msg) = match &ev.outcome {
                ControlOutcome::Failed { reason } => {
                    (AssuranceExceptionSeverity::RequiredFailure, reason.clone())
                }
                ControlOutcome::NotEvaluated { reason } => {
                    (AssuranceExceptionSeverity::MissingEvidence, reason.clone())
                }
                ControlOutcome::Warning { reason } => {
                    (AssuranceExceptionSeverity::Warning, reason.clone())
                }
                ControlOutcome::Passed | ControlOutcome::NotApplicable { .. } => continue,
            };
            out.push(AssuranceExceptionRecord {
                exception_id: format!("ctl-{i:04}"),
                family: ControlFamily::from_control_id(&ev.control_id),
                control_id: ev.control_id.clone(),
                severity: sev,
                comparison_rule: ev.comparison_rule.clone(),
                message: msg,
                basis: None,
                block_id: None,
                scenario_index: None,
                policy_id: None,
                period_month: None,
                expected: None,
                actual: None,
                signed_difference: None,
                abs_difference: None,
                tolerance: None,
                source_evidence: ev
                    .required_evidence
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "control_report".to_string()),
                replay_reference: replay_ref_for_policy(manifest, None),
            });
        }
    }

    out
}

fn probe_evidence_stores(
    output_dir: &Path,
    manifest: &RunManifest,
    simulated_unavailable: &[(EvidenceStoreKind, String, String)],
) -> Vec<EvidenceStoreStatus> {
    let mut stores = vec![EvidenceStoreStatus {
        store: EvidenceStoreKind::ManifestStore,
        store_name: "runs_dir".to_string(),
        required: true,
        status: StoreAvailability::Available,
        detail: format!("RunManifest '{}' verified on disk", manifest.run_id),
    }];

    if let Some(ref prov) = manifest.replay_provenance {
        let st = match load_replay_bundle(output_dir, &manifest.run_id) {
            Ok(bundle) => match bundle.compute_digest() {
                Ok(d) if d == prov.bundle_digest => (
                    StoreAvailability::Available,
                    format!("replay bundle digest {} verified", &d[..d.len().min(12)]),
                ),
                Ok(d) => (
                    StoreAvailability::RetrievalFailed,
                    format!(
                        "replay bundle digest mismatch: {} != {}",
                        d, prov.bundle_digest
                    ),
                ),
                Err(e) => (StoreAvailability::RetrievalFailed, e),
            },
            Err(e) => (
                StoreAvailability::Unavailable,
                format!("{:?}: {}", e.kind, e.detail),
            ),
        };
        stores.push(EvidenceStoreStatus {
            store: EvidenceStoreKind::ReplayBundleStore,
            store_name: "replay_store".to_string(),
            required: true,
            status: st.0,
            detail: st.1,
        });
    }

    for (kind, name, reason) in simulated_unavailable {
        stores.retain(|s| s.store != *kind || s.store_name != *name);
        stores.push(EvidenceStoreStatus {
            store: *kind,
            store_name: name.clone(),
            required: true,
            status: StoreAvailability::Unavailable,
            detail: reason.clone(),
        });
    }
    stores
}

/// Request arguments for building an immutable [`AssuranceEvidenceSummary`] from disk (`#649`).
pub struct DiskAssuranceRequest<'a> {
    pub output_dir: &'a Path,
    pub run_id: &'a str,
    pub assurance_id: String,
    pub simulated_unavailable_stores: &'a [(EvidenceStoreKind, String, String)],
}

/// Load a persisted run manifest, probe required evidence stores, extract all
/// exceptions, and evaluate `AUD-01..03` without mutating the source manifest.
pub fn build_assurance_summary_on_disk(
    req: DiskAssuranceRequest<'_>,
) -> Result<AssuranceEvidenceSummary, String> {
    validate_run_id(req.run_id)?;
    validate_run_id(&req.assurance_id)?;

    let mpath = run_manifest_path(req.output_dir, req.run_id);
    let raw = fs::read(&mpath).map_err(|e| format!("read '{}': {e}", mpath.display()))?;
    let manifest_sha256 = sha256_hex(&raw);
    let manifest: RunManifest =
        serde_json::from_slice(&raw).map_err(|e| format!("parse '{}': {e}", mpath.display()))?;
    if manifest.run_id != req.run_id {
        return Err(format!(
            "manifest '{}' has mismatched run_id '{}'",
            mpath.display(),
            manifest.run_id
        ));
    }

    let control_report = manifest.control_report.as_ref().ok_or_else(|| {
        format!(
            "RunManifest '{}' has no control_report for AUD-01 rollup",
            req.run_id
        )
    })?;
    let rq = manifest
        .result_quality
        .ok_or_else(|| format!("RunManifest '{}' missing result_quality", req.run_id))?;
    let ps = manifest
        .publication_status
        .ok_or_else(|| format!("RunManifest '{}' missing publication_status", req.run_id))?;

    let fam_obs = extract_manifest_family_observations(&manifest);
    let exceptions = extract_manifest_exceptions(&manifest);
    let stores = probe_evidence_stores(req.output_dir, &manifest, req.simulated_unavailable_stores);
    let links = load_corrective_links(req.output_dir, req.run_id)?;
    let replay_digest = manifest
        .replay_provenance
        .as_ref()
        .map(|p| p.bundle_digest.clone());

    Ok(evaluate_assurance_summary(AssuranceSummaryInput {
        assurance_id: req.assurance_id,
        run_id: manifest.run_id,
        manifest_sha256,
        job_status: manifest.status,
        result_quality: rq,
        publication_status: ps,
        control_report,
        family_observations: &fam_obs,
        exceptions,
        evidence_stores: stores,
        corrective_links: links,
        replay_bundle_digest: replay_digest,
    }))
}
