//! End-to-end replay input tests for `#850` (D1 credit spread & D2 lossless snapshot).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use actuarial_math::common::replay::ReplayBundleManifest;
use serde_json::{Value, json};

fn run_cli(args: &[&str]) -> (i32, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rips-engine"))
        .args(args)
        .output()
        .expect("spawn rips-engine");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let last_json = stdout
        .lines()
        .rev()
        .find_map(|line| {
            let v: Value = serde_json::from_str(line).ok()?;
            (v.get("type").and_then(Value::as_str) == Some("run_completed")
                || v.get("outcome").is_some())
            .then_some(v)
        })
        .unwrap_or(Value::Null);
    (
        out.status.code().unwrap_or(-1),
        last_json,
        format!("{stdout}\n{stderr}"),
    )
}

fn load_bundle(out_dir: &Path, run_id: &str) -> ReplayBundleManifest {
    let p = out_dir
        .join("runs")
        .join(format!("{run_id}.replay/bundle.json"));
    serde_json::from_slice(&fs::read(p).expect("read bundle.json")).expect("parse bundle.json")
}

fn run_ul_scenarios(tmp: &Path, months: u32, spread: &str, out_name: &str) -> (PathBuf, String) {
    let data = common::synthetic_data_dir();
    let sdir = data.join("scenarios/airg-sample");
    let csv = tmp.join("one_ul.csv");
    fs::write(
        &csv,
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
         1,ul_standard,45,M,PF,250000,2800,Monthly,2021-11-01\n",
    )
    .unwrap();
    let cfg = tmp.join("cfg.json");
    fs::write(
        &cfg,
        json!({
            "projection_date": "2026-01-01",
            "contract_source": "csv",
            "contract_file": csv.to_str().unwrap(),
            "projection_months": months,
            "products": ["ul_standard"]
        })
        .to_string(),
    )
    .unwrap();
    let out = tmp.join(out_name);
    let (c, js, d) = run_cli(&[
        "run-scenarios",
        "--config",
        cfg.to_str().unwrap(),
        "--scenario-dir",
        sdir.to_str().unwrap(),
        "--data-dir",
        data.to_str().unwrap(),
        "--output-dir",
        out.to_str().unwrap(),
        "--credit-spread",
        spread,
        "--max-scenarios",
        "3",
    ]);
    assert_eq!(c, 0, "run-scenarios {spread} failed:\n{d}");
    (out, js["run_id"].as_str().unwrap().to_string())
}

fn assert_verify_and_replay_exact(run_id: &str, out: &Path) {
    for cmd in ["verify-run", "replay-run"] {
        let (ec, ejs, ediag) = run_cli(&[
            cmd,
            "--run-id",
            run_id,
            "--output-dir",
            out.to_str().unwrap(),
        ]);
        assert_eq!(ec, 0, "{cmd} failed:\n{ediag}");
        assert_eq!(ejs["outcome"], "exact_reproduction");
    }
}

fn ending_asset_mv(out_dir: &Path, run_id: &str) -> f64 {
    load_bundle(out_dir, run_id)
        .output_summary
        .metrics
        .iter()
        .find(|m| m.metric_name.contains("asset_market_value"))
        .map(|m| m.value)
        .expect("ending asset market value")
}

#[test]
fn non_default_credit_spread_replays_bit_identically() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let (out_25, run_25) = run_ul_scenarios(tmp.path(), 12, "0.025", "out_25");
    let b25 = load_bundle(&out_25, &run_25);
    assert_eq!(
        b25.execution_settings.settings_version.as_deref(),
        Some("v2")
    );
    assert_eq!(b25.execution_settings.scenario_credit_spread, Some(0.025));
    assert_verify_and_replay_exact(&run_25, &out_25);

    let (out_10, run_10) = run_ul_scenarios(tmp.path(), 12, "0.01", "out_10");
    assert_ne!(
        ending_asset_mv(&out_25, &run_25).to_bits(),
        ending_asset_mv(&out_10, &run_10).to_bits()
    );
}

#[test]
fn legacy_scenarios_bundle_without_spread_fails_as_unavailable_prerequisites() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let (out_dir, run_id) = run_ul_scenarios(tmp.path(), 6, "0.025", "out");
    let mut bundle = load_bundle(&out_dir, &run_id);
    bundle.execution_settings.settings_version = None;
    bundle.execution_settings.scenario_credit_spread = None;
    let sealed = bundle.with_computed_digest().expect("recompute digest");
    let bp = out_dir
        .join("runs")
        .join(format!("{run_id}.replay/bundle.json"));
    fs::write(bp, serde_json::to_vec_pretty(&sealed).unwrap()).unwrap();

    for cmd in ["verify-run", "replay-run"] {
        let (ec, ejs, ediag) = run_cli(&[
            cmd,
            "--run-id",
            &run_id,
            "--output-dir",
            out_dir.to_str().unwrap(),
        ]);
        assert_ne!(ec, 0, "{cmd} must fail on legacy bundle:\n{ediag}");
        assert_eq!(
            ejs["outcome"], "unavailable_prerequisites",
            "{cmd}:\n{ediag}"
        );
        assert_eq!(
            ejs["first_missing_or_changed"]["kind"],
            "missing_execution_setting"
        );
        assert!(
            ejs["first_missing_or_changed"]["detail"]
                .as_str()
                .unwrap_or("")
                .contains("scenario_credit_spread")
        );
    }
}

fn snap_contract(policy_id: u64, product_id: &str, overrides: Value) -> Value {
    let mut base = json!({
        "policy_id": policy_id, "product_id": product_id, "gender": "F", "risk_class": "NS",
        "issue_age": 42, "face_amount": 100000.0, "annual_premium": 0.0, "premium_mode": null,
        "issue_date": "2021-01-01", "loan_balance": 0.0, "audit": false, "db_option": null,
        "minimum_monthly_premium": null, "fund_value": 0.0, "premium_offset": false,
        "par_wl": null, "loan_accrued_interest": 0.0, "loan_rate": null,
        "loaned_fund_spread": null, "fixed_annuity": null, "va_inforce": null,
        "rila_inforce": null, "inforce": null
    });
    for (k, v) in overrides.as_object().unwrap() {
        base[k] = v.clone();
    }
    base
}

#[test]
fn snapshot_contract_source_replays_via_cli() {
    let data = common::synthetic_data_dir();
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let snap_path = tmp.path().join("contracts.v1.json");
    let snap = json!({
        "format_version": "v1",
        "contracts": [
            snap_contract(1, "iul_accumulation", json!({
                "risk_class": "PF", "face_amount": 500000.0, "annual_premium": 6000.0,
                "premium_mode": 12, "issue_date": "2023-01-01",
                "db_option": "IncreasingB", "minimum_monthly_premium": 0.0
            })),
            snap_contract(2, "WL_20PAY_LOAN", json!({
                "gender": "M", "issue_age": 45, "face_amount": 250000.0,
                "annual_premium": 3600.0, "loan_balance": 5000.0,
                "loan_accrued_interest": 125.5, "loan_rate": 0.055
            })),
            snap_contract(3, "VA_GLWB", json!({
                "issue_age": 62,
                "va_inforce": {
                    "contract_value": 100000.0, "gmdb_base": 105000.0, "gmwb_base": 102000.0,
                    "gmab_base": 0.0, "maturity_date": null, "gmmb_base": 0.0, "gmib_base": 0.0,
                    "gmwb_balance": 0.0, "gmwb_withdrawal_rate": null, "rollup_rate": null,
                    "cumulative_withdrawals": 0.0
                }
            }))
        ],
        "separate_account_allocations": {
            "3": { "total_value": 100000.0, "weights": { "Equity": 0.6, "FixedIncome": 0.4 } }
        }
    });
    fs::write(&snap_path, serde_json::to_vec_pretty(&snap).unwrap()).unwrap();
    let cfg = tmp.path().join("cfg.json");
    fs::write(
        &cfg,
        json!({
            "projection_date": "2026-01-01", "contract_source": "snapshot",
            "contract_file": snap_path.to_str().unwrap(), "projection_months": 12,
            "products": ["iul_accumulation", "WL_20PAY_LOAN", "VA_GLWB"]
        })
        .to_string(),
    )
    .unwrap();
    let out = tmp.path().join("out");
    let (c, js, d) = run_cli(&[
        "run",
        "--config",
        cfg.to_str().unwrap(),
        "--data-dir",
        data.to_str().unwrap(),
        "--output-dir",
        out.to_str().unwrap(),
        "--dry-run",
        "--write-monthly-json",
    ]);
    assert_eq!(c, 0, "rips-engine run with snapshot failed:\n{d}");
    assert_verify_and_replay_exact(js["run_id"].as_str().unwrap(), &out);

    for bad_inforce in [-1.0, 2.0] {
        let mut bad_snap = snap.clone();
        bad_snap["contracts"][0]["inforce"] = json!(bad_inforce);
        fs::write(&snap_path, serde_json::to_vec(&bad_snap).unwrap()).unwrap();
        let (ec, _, diag) = run_cli(&[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--output-dir",
            out.to_str().unwrap(),
            "--dry-run",
        ]);
        assert_ne!(ec, 0, "inforce={bad_inforce} must be rejected:\n{diag}");
        assert!(
            diag.contains("bad inforce"),
            "inforce={bad_inforce}:\n{diag}"
        );
    }
}
