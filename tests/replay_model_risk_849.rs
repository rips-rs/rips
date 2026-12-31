//! End-to-end replay tests for `#849`:
//! 1. Moving the entire original input directory away still replays a newly
//!    captured `model_risk` scenario run cleanly from its bundle.
//! 2. Replacing the live baseline file after capture does not affect replay;
//!    tampering with the pinned baseline blob yields `unavailable_prerequisites`;
//!    cleanly swapping the pinned baseline to a different spread yields
//!    `mismatch` on `MODEL_RISK_DRIFT`.
//! 3. A legacy bundle lacking `model_risk_baseline` fails loudly with
//!    `unavailable_prerequisites` naming `model_risk_baseline` and
//!    `model_risk.baseline_scenarios_file` (never falling back to the live file).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use actuarial_math::common::replay::ReplayBundleManifest;
use actuarial_math::common::sha256_hex;
use serde_json::{Value, json};

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap_or_else(|e| panic!("mkdir {}: {e}", dst.display()));
    for ent in fs::read_dir(src).unwrap_or_else(|e| panic!("readdir {}: {e}", src.display())) {
        let ent = ent.expect("dir entry");
        let ty = ent.file_type().expect("file type");
        let src_path = ent.path();
        let dst_path = dst.join(ent.file_name());
        if ty.is_dir() {
            copy_dir_all(&src_path, &dst_path);
        } else if ty.is_file() {
            fs::copy(&src_path, &dst_path).unwrap_or_else(|e| {
                panic!("copy {} -> {}: {e}", src_path.display(), dst_path.display())
            });
        }
    }
}

fn stage_input_root(dst_root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let src_root = common::synthetic_run_root();
    let src_data = common::synthetic_data_dir();
    let data_dir = dst_root.join("data");
    for sub in [
        "products",
        "assumptions",
        "assumption-components",
        "projection-assumptions",
        "valuation-methods",
        "tables",
        "scenarios/airg-sample",
    ] {
        copy_dir_all(&src_data.join(sub), &data_dir.join(sub));
    }
    let cfg_dir = dst_root.join("config");
    fs::create_dir_all(&cfg_dir).expect("mkdir config");
    fs::copy(
        src_root.join("config/product_mappings.toml"),
        cfg_dir.join("product_mappings.toml"),
    )
    .expect("copy product_mappings");

    let inforce_dir = data_dir.join("inforce");
    fs::create_dir_all(&inforce_dir).expect("mkdir inforce");
    let contract_csv = inforce_dir.join("one_ul.csv");
    fs::write(
        &contract_csv,
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
         1,ul_standard,45,M,PF,250000,2800,Monthly,2021-11-01\n",
    )
    .expect("write one_ul.csv");

    let scenario_dir = data_dir.join("scenarios/airg-sample");
    let baseline_dir = dst_root.join("baselines");
    fs::create_dir_all(&baseline_dir).expect("mkdir baselines");
    (data_dir, scenario_dir, baseline_dir)
}

fn run_cli(args: &[&str]) -> (i32, Value, String) {
    let bin = env!("CARGO_BIN_EXE_rips-engine");
    let out = Command::new(bin)
        .args(args)
        .output()
        .expect("spawn rips-engine");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let last_json = stdout
        .lines()
        .rev()
        .find_map(|line| {
            let v: Value = serde_json::from_str(line).ok()?;
            (v.get("type").and_then(|t| t.as_str()) == Some("run_completed")
                || v.get("outcome").is_some())
            .then_some(v)
        })
        .unwrap_or(Value::Null);
    (
        code,
        last_json,
        format!("stdout:\n{stdout}\nstderr:\n{stderr}"),
    )
}

fn run_scenarios_once(
    cfg_path: &Path,
    data_dir: &Path,
    scenario_dir: &Path,
    out_dir: &Path,
    credit_spread: &str,
) -> (String, PathBuf) {
    let (code, js, diag) = run_cli(&[
        "run-scenarios",
        "--config",
        cfg_path.to_str().unwrap(),
        "--scenario-dir",
        scenario_dir.to_str().unwrap(),
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--output-dir",
        out_dir.to_str().unwrap(),
        "--credit-spread",
        credit_spread,
        "--max-scenarios",
        "3",
    ]);
    assert_eq!(code, 0, "run-scenarios failed:\n{diag}");
    let run_id = js["run_id"].as_str().expect("run_id").to_string();
    let scen_json = out_dir
        .join("runs")
        .join(format!("{run_id}_scenarios.json"));
    assert!(scen_json.is_file(), "missing {}", scen_json.display());
    (run_id, scen_json)
}

fn load_bundle(out_dir: &Path, run_id: &str) -> ReplayBundleManifest {
    let p = out_dir
        .join("runs")
        .join(format!("{run_id}.replay"))
        .join("bundle.json");
    let raw = fs::read(&p).expect("read bundle.json");
    serde_json::from_slice(&raw).expect("parse bundle.json")
}

fn write_bundle(out_dir: &Path, run_id: &str, bundle: ReplayBundleManifest) {
    let sealed = bundle.with_computed_digest().expect("recompute digest");
    let p = out_dir
        .join("runs")
        .join(format!("{run_id}.replay"))
        .join("bundle.json");
    fs::write(&p, serde_json::to_vec_pretty(&sealed).expect("serialize")).expect("write bundle");
}

#[test]
fn model_risk_replay_survives_moving_entire_input_directory_away() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let orig_root = tmp.path().join("orig_inputs");
    let moved_root = tmp.path().join("moved_away_inputs");
    let out_dir = tmp.path().join("out");
    let base_out = tmp.path().join("base_out");
    let (data_dir, scenario_dir, baseline_dir) = stage_input_root(&orig_root);

    let base_cfg = tmp.path().join("base_cfg.json");
    fs::write(
        &base_cfg,
        json!({
            "projection_date": "2026-01-01",
            "products": ["ul_standard"],
            "contract_source": "csv",
            "contract_file": "inforce/one_ul.csv",
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false
        })
        .to_string(),
    )
    .expect("write base cfg");
    let (_base_id, base_scen_path) =
        run_scenarios_once(&base_cfg, &data_dir, &scenario_dir, &base_out, "0.01");

    let live_baseline = baseline_dir.join("baseline_scenarios.json");
    fs::copy(&base_scen_path, &live_baseline).expect("copy baseline");

    let mr_cfg = tmp.path().join("mr_cfg.json");
    fs::write(
        &mr_cfg,
        json!({
            "projection_date": "2026-01-01",
            "products": ["ul_standard"],
            "contract_source": "csv",
            "contract_file": "inforce/one_ul.csv",
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false,
            "model_risk": {
                "cte_level": 0.70,
                "order": "w1",
                "baseline_scenarios_file": live_baseline
            }
        })
        .to_string(),
    )
    .expect("write mr cfg");
    let (mr_id, _) = run_scenarios_once(&mr_cfg, &data_dir, &scenario_dir, &out_dir, "0.01");

    // Verify bundle explicitly pins model_risk_baseline with config_path and drift metrics.
    let bundle = load_bundle(&out_dir, &mr_id);
    let baseline_art = bundle
        .artifacts
        .iter()
        .find(|a| a.artifact_id == "model_risk_baseline")
        .expect("model_risk_baseline artifact must be pinned");
    assert_eq!(
        baseline_art.role,
        actuarial_math::common::ArtifactRole::ModelRiskBaseline
    );
    assert_eq!(
        baseline_art.config_path,
        vec![
            "model_risk".to_string(),
            "baseline_scenarios_file".to_string()
        ]
    );
    assert!(
        bundle
            .output_summary
            .metrics
            .iter()
            .any(|m| m.scope_id == "MODEL_RISK_DRIFT"
                && m.metric_name == "final_total_account_value:w1"),
        "output_summary must include MODEL_RISK_DRIFT W1 metric"
    );

    // Move the ENTIRE original input directory (data, scenarios, baseline) away.
    fs::rename(&orig_root, &moved_root).expect("move entire input dir away");
    assert!(!orig_root.exists());

    let (v_code, v_js, v_diag) = run_cli(&[
        "verify-run",
        "--run-id",
        &mr_id,
        "--output-dir",
        out_dir.to_str().unwrap(),
        "--verify-run-id",
        "verify-moved-849",
    ]);
    assert_eq!(v_code, 0, "verify-run failed:\n{v_diag}");
    assert_eq!(v_js["outcome"], "exact_reproduction");
    assert_eq!(v_js["publication_status"], "eligible");

    let (r_code, r_js, r_diag) = run_cli(&[
        "replay-run",
        "--run-id",
        &mr_id,
        "--output-dir",
        out_dir.to_str().unwrap(),
        "--replay-run-id",
        "replay-moved-849",
    ]);
    assert_eq!(r_code, 0, "replay-run failed:\n{r_diag}");
    assert_eq!(r_js["outcome"], "exact_reproduction");
    assert_eq!(r_js["result_quality"], "completed");
    assert_eq!(r_js["publication_status"], "eligible");
    assert!(
        r_js["compared_metrics"].as_u64().unwrap() >= bundle.output_summary.metrics.len() as u64,
        "replay must compare all metrics including drift metrics"
    );
}

#[test]
fn model_risk_replay_ignores_replaced_live_baseline_and_fails_on_changed_pinned_baseline() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let orig_root = tmp.path().join("orig_inputs");
    let out_dir = tmp.path().join("out");
    let base_out = tmp.path().join("base_out");
    let (data_dir, scenario_dir, baseline_dir) = stage_input_root(&orig_root);

    let base_cfg = tmp.path().join("base_cfg.json");
    fs::write(
        &base_cfg,
        json!({
            "projection_date": "2026-01-01",
            "products": ["ul_standard"],
            "contract_source": "csv",
            "contract_file": "inforce/one_ul.csv",
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false
        })
        .to_string(),
    )
    .expect("write base cfg");
    let (_, base_01_path) =
        run_scenarios_once(&base_cfg, &data_dir, &scenario_dir, &base_out, "0.01");
    let (_, base_025_path) =
        run_scenarios_once(&base_cfg, &data_dir, &scenario_dir, &base_out, "0.025");

    let live_baseline = baseline_dir.join("baseline_scenarios.json");
    fs::copy(&base_01_path, &live_baseline).expect("copy 0.01 baseline");

    let mr_cfg = tmp.path().join("mr_cfg.json");
    fs::write(
        &mr_cfg,
        json!({
            "projection_date": "2026-01-01",
            "products": ["ul_standard"],
            "contract_source": "csv",
            "contract_file": "inforce/one_ul.csv",
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false,
            "model_risk": {
                "cte_level": 0.70,
                "order": "w1",
                "baseline_scenarios_file": live_baseline
            }
        })
        .to_string(),
    )
    .expect("write mr cfg");
    let (mr_id, _) = run_scenarios_once(&mr_cfg, &data_dir, &scenario_dir, &out_dir, "0.01");

    // 1. Overwrite live baseline with 0.025-spread output -> replay still ignores it and reproduces identically.
    let alt_bytes = fs::read(&base_025_path).expect("read 0.025 baseline");
    fs::write(&live_baseline, &alt_bytes).expect("overwrite live baseline");
    let (r_ok, r_ok_js, r_ok_diag) = run_cli(&[
        "replay-run",
        "--run-id",
        &mr_id,
        "--output-dir",
        out_dir.to_str().unwrap(),
        "--replay-run-id",
        "replay-live-overwritten-849",
    ]);
    assert_eq!(
        r_ok, 0,
        "replay with overwritten live baseline failed:\n{r_ok_diag}"
    );
    assert_eq!(r_ok_js["outcome"], "exact_reproduction");
    assert_eq!(r_ok_js["publication_status"], "eligible");

    // 2. Tamper 1 byte in the pinned blob -> unavailable_prerequisites (hash_mismatch).
    let orig_bundle = load_bundle(&out_dir, &mr_id);
    let baseline_art = orig_bundle
        .artifacts
        .iter()
        .find(|a| a.artifact_id == "model_risk_baseline")
        .expect("baseline artifact");
    let blob_path = out_dir.join("runs/blobs").join(&baseline_art.blob_sha256);
    let orig_blob_bytes = fs::read(&blob_path).expect("read orig blob");
    let mut tampered = orig_blob_bytes.clone();
    tampered[0] ^= 0x01;
    fs::write(&blob_path, &tampered).expect("tamper blob");

    let (t_code, t_js, _) = run_cli(&[
        "replay-run",
        "--run-id",
        &mr_id,
        "--output-dir",
        out_dir.to_str().unwrap(),
        "--replay-run-id",
        "replay-tampered-blob-849",
    ]);
    assert_eq!(t_code, 1);
    assert_eq!(t_js["outcome"], "unavailable_prerequisites");
    assert_eq!(t_js["first_missing_or_changed"]["kind"], "hash_mismatch");
    assert_eq!(
        t_js["first_missing_or_changed"]["artifact_id"],
        "model_risk_baseline"
    );

    // Restore original blob, then cleanly swap the pinned baseline artifact to 0.025 bytes.
    fs::write(&blob_path, &orig_blob_bytes).expect("restore blob");
    let alt_sha = sha256_hex(&alt_bytes);
    fs::write(out_dir.join("runs/blobs").join(&alt_sha), &alt_bytes).expect("write alt blob");
    let mut swapped_bundle = orig_bundle;
    for a in &mut swapped_bundle.artifacts {
        if a.artifact_id == "model_risk_baseline" {
            a.blob_sha256 = alt_sha.clone();
            a.byte_len = alt_bytes.len() as u64;
        }
    }
    write_bundle(&out_dir, &mr_id, swapped_bundle);

    let (m_code, m_js, m_diag) = run_cli(&[
        "replay-run",
        "--run-id",
        &mr_id,
        "--output-dir",
        out_dir.to_str().unwrap(),
        "--replay-run-id",
        "replay-swapped-baseline-849",
    ]);
    assert_eq!(m_code, 1, "expected mismatch exit 1:\n{m_diag}");
    assert_eq!(m_js["outcome"], "mismatch");
    assert_eq!(m_js["publication_status"], "blocked");
    assert_eq!(m_js["first_divergence"]["scope_id"], "MODEL_RISK_DRIFT");
    assert!(
        m_js["first_divergence"]["abs_diff"].as_f64().unwrap() > 0.0,
        "expected non-zero drift divergence, got {}",
        m_js["first_divergence"]
    );
}

#[test]
fn legacy_bundle_missing_model_risk_baseline_explains_missing_prerequisite() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let orig_root = tmp.path().join("orig_inputs");
    let out_dir = tmp.path().join("out");
    let base_out = tmp.path().join("base_out");
    let (data_dir, scenario_dir, baseline_dir) = stage_input_root(&orig_root);

    let base_cfg = tmp.path().join("base_cfg.json");
    fs::write(
        &base_cfg,
        json!({
            "projection_date": "2026-01-01",
            "products": ["ul_standard"],
            "contract_source": "csv",
            "contract_file": "inforce/one_ul.csv",
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false
        })
        .to_string(),
    )
    .expect("write base cfg");
    let (_, base_scen_path) =
        run_scenarios_once(&base_cfg, &data_dir, &scenario_dir, &base_out, "0.01");

    let live_baseline = baseline_dir.join("baseline_scenarios.json");
    fs::copy(&base_scen_path, &live_baseline).expect("copy baseline");

    let mr_cfg = tmp.path().join("mr_cfg.json");
    fs::write(
        &mr_cfg,
        json!({
            "projection_date": "2026-01-01",
            "products": ["ul_standard"],
            "contract_source": "csv",
            "contract_file": "inforce/one_ul.csv",
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false,
            "model_risk": {
                "cte_level": 0.70,
                "order": "w1",
                "baseline_scenarios_file": live_baseline
            }
        })
        .to_string(),
    )
    .expect("write mr cfg");
    let (mr_id, _) = run_scenarios_once(&mr_cfg, &data_dir, &scenario_dir, &out_dir, "0.01");

    // Simulate a legacy bundle created before #849 (without model_risk_baseline artifact),
    // while leaving the live baseline file untouched on disk.
    let mut legacy = load_bundle(&out_dir, &mr_id);
    legacy
        .artifacts
        .retain(|a| a.artifact_id != "model_risk_baseline");
    write_bundle(&out_dir, &mr_id, legacy);

    for (cmd, id_flag, label) in [
        ("verify-run", "--verify-run-id", "verify-legacy-849"),
        ("replay-run", "--replay-run-id", "replay-legacy-849"),
    ] {
        let (code, js, diag) = run_cli(&[
            cmd,
            "--run-id",
            &mr_id,
            "--output-dir",
            out_dir.to_str().unwrap(),
            id_flag,
            label,
        ]);
        assert_eq!(
            code, 1,
            "{cmd} must exit 1 on missing prerequisite:\n{diag}"
        );
        assert_eq!(js["outcome"], "unavailable_prerequisites");
        assert_eq!(js["result_quality"], "failed");
        assert_eq!(js["publication_status"], "blocked");
        let anom = &js["first_missing_or_changed"];
        assert_eq!(anom["kind"], "missing_blob");
        assert_eq!(anom["artifact_id"], "model_risk_baseline");
        assert_eq!(anom["role"], "model_risk_baseline");
        assert!(
            anom["detail"]
                .as_str()
                .unwrap_or("")
                .contains("model_risk.baseline_scenarios_file"),
            "anomaly detail must explain missing prerequisite, got {anom}"
        );
    }
}
