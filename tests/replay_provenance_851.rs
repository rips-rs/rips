//! End-to-end replay provenance tests for `#851` (canonical `control_evidence_digest`,
//! observed inner-manifest execution settings/device, and simulation overrides).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use actuarial_math::common::replay::{CONTROL_EVIDENCE_DIGEST_UNAVAILABLE, ReplayBundleManifest};
use serde_json::{Value, json};

fn run_cli(args: &[&str]) -> (i32, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rips-engine"))
        .args(args)
        .output()
        .expect("spawn rips-engine");
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    let se = String::from_utf8_lossy(&out.stderr).to_string();
    let js = so
        .lines()
        .rev()
        .find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            (v.get("type") == Some(&json!("run_completed")) || v.get("outcome").is_some())
                .then_some(v)
        })
        .unwrap_or(Value::Null);
    (out.status.code().unwrap_or(-1), js, format!("{so}\n{se}"))
}

fn load_json<T: serde::de::DeserializeOwned>(p: PathBuf) -> T {
    serde_json::from_slice(&fs::read(p).expect("read json")).expect("parse json")
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn write_cfg(tmp: &Path, name: &str, csv: &Path, months: u32) -> PathBuf {
    let cfg = tmp.join(name);
    let body = json!({
        "projection_date": "2026-01-01", "contract_source": "csv",
        "contract_file": csv, "projection_months": months, "products": ["ul_standard"]
    });
    fs::write(&cfg, body.to_string()).unwrap();
    cfg
}

fn run_proj(tmp: &Path, tag: &str, csv_body: &str) -> (PathBuf, String, ReplayBundleManifest) {
    let data = common::synthetic_data_dir();
    let csv = tmp.join(format!("{tag}.csv"));
    fs::write(&csv, csv_body).unwrap();
    let cfg = write_cfg(tmp, &format!("{tag}.json"), &csv, 12);
    let out = tmp.join(format!("out_{tag}"));
    let (cs, ds, os) = (
        cfg.to_str().unwrap(),
        data.to_str().unwrap(),
        out.to_str().unwrap(),
    );
    let (c, js, d) = run_cli(&[
        "run",
        "--config",
        cs,
        "--data-dir",
        ds,
        "--output-dir",
        os,
        "--dry-run",
        "--write-monthly-json",
    ]);
    assert_eq!(c, 0, "run {tag} failed:\n{d}");
    let id = js["run_id"].as_str().unwrap().to_string();
    let b = load_json(out.join(format!("runs/{id}.replay/bundle.json")));
    (out, id, b)
}

#[test]
fn control_evidence_digest_and_observed_replay_provenance_e2e() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let hdr = "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n";
    let one = format!("{hdr}1,ul_standard,45,M,PF,250000,2800,Monthly,2021-11-01\n");
    let two = format!("{one}2,ul_standard,38,F,NS,150000,1800,Monthly,2022-05-01\n");
    let (out1, run1, b1) = run_proj(tmp.path(), "one", &one);
    let (_out2, _run2, b2) = run_proj(tmp.path(), "two", &two);
    let (ev1, ev2) = (
        &b1.execution_settings.control_evidence_digest,
        &b2.execution_settings.control_evidence_digest,
    );
    assert!(is_sha256_hex(ev1) && is_sha256_hex(ev2));
    assert_ne!(ev1, CONTROL_EVIDENCE_DIGEST_UNAVAILABLE);
    assert_eq!(
        b1.numerical_policy.policy_hash,
        b2.numerical_policy.policy_hash
    );
    assert!(ev1 != &b1.numerical_policy.policy_hash && ev2 != &b2.numerical_policy.policy_hash);
    assert_ne!(ev1, ev2, "changed control evidence must change digest");

    let data = common::synthetic_data_dir();
    let scfg = write_cfg(tmp.path(), "scen.json", &tmp.path().join("one.csv"), 6);
    let sdir = data.join("scenarios/airg-sample");
    let sout = tmp.path().join("out_scen");
    let (sc, sjs, sd) = run_cli(&[
        "run-scenarios",
        "--config",
        scfg.to_str().unwrap(),
        "--scenario-dir",
        sdir.to_str().unwrap(),
        "--data-dir",
        data.to_str().unwrap(),
        "--output-dir",
        sout.to_str().unwrap(),
        "--max-scenarios",
        "2",
    ]);
    assert_eq!(sc, 0, "run-scenarios failed:\n{sd}");
    let srid = sjs["run_id"].as_str().unwrap();
    let sb: ReplayBundleManifest = load_json(sout.join(format!("runs/{srid}.replay/bundle.json")));
    let sev = &sb.execution_settings.control_evidence_digest;
    assert!(is_sha256_hex(sev) && sev != &sb.numerical_policy.policy_hash);

    let os = out1.to_str().unwrap();
    let (rc, rjs, rd) = run_cli(&[
        "replay-run",
        "--run-id",
        &run1,
        "--output-dir",
        os,
        "--replay-run-id",
        "rep-normal",
    ]);
    assert_eq!(rc, 0, "replay-run failed:\n{rd}");
    assert_eq!(rjs["outcome"], "exact_reproduction");
    assert_eq!(
        (&rjs["expected_device"], &rjs["observed_device"]),
        (&json!("cpu_f64"), &json!("cpu_f64"))
    );
    assert_eq!(rjs["simulation_overrides"], json!([]));
    let rm: Value = load_json(out1.join("runs/rep-normal.json"));
    let rv = &rm["replay_verification"];
    assert_eq!(rv["observed_execution_settings"]["run_mode"], "projection");
    assert_eq!(rv["observed_execution_settings"]["gpu_attached"], false);
    assert_eq!(
        (&rv["expected_device"], &rv["observed_device"]),
        (&json!("cpu_f64"), &json!("cpu_f64"))
    );
    assert!(rv.get("simulation_overrides").is_none());

    let (oc, ojs, od) = run_cli(&[
        "replay-run",
        "--run-id",
        &run1,
        "--output-dir",
        os,
        "--replay-run-id",
        "rep-sim",
        "--observed-device",
        "gpu_f32:Vulkan:TestGPU",
        "--allow-device-change",
        "--approved-by",
        "qa-lead",
        "--device-reason",
        "simulation test",
    ]);
    assert_eq!(oc, 0, "replay-run override failed:\n{od}");
    assert_eq!(
        (&ojs["outcome"], &ojs["observed_device"]),
        (
            &json!("approved_equivalence"),
            &json!("gpu_f32:Vulkan:TestGPU")
        )
    );
    let ovs = ojs["simulation_overrides"].as_array().unwrap();
    assert!(
        ovs.len() == 1
            && ovs[0]
                .as_str()
                .unwrap()
                .contains("observed_device_override")
    );
    let om: Value = load_json(out1.join("runs/rep-sim.json"));
    assert!(
        om["replay_verification"]["advisory_disclosures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v
                .as_str()
                .unwrap_or("")
                .contains("device_simulation_override"))
    );

    // `replay-trace` does not run `prepare_pre_replay_controls`: must mark digest unavailable.
    let (tc, tjs, td) = run_cli(&[
        "replay-trace",
        "--run-id",
        &run1,
        "--policy-id",
        "1",
        "--output-dir",
        os,
        "--replay-run-id",
        "trace-check",
    ]);
    assert_eq!(tc, 0, "replay-trace failed:\n{td}");
    assert_eq!(tjs["outcome"], "exact_reproduction");
    let tm: Value = load_json(out1.join("runs/trace-check.json"));
    let trv = &tm["replay_verification"];
    assert_eq!(
        (
            &trv["outcome"],
            &trv["expected_device"],
            &trv["observed_device"]
        ),
        (
            &json!("exact_reproduction"),
            &json!("cpu_f64"),
            &json!("cpu_f64")
        )
    );
    let tes = &trv["observed_execution_settings"];
    assert_eq!(tes["run_mode"], "replay_trace");
    assert_eq!(
        tes["control_evidence_digest"],
        CONTROL_EVIDENCE_DIGEST_UNAVAILABLE
    );
    assert_ne!(tes["control_evidence_digest"], ev1.as_str());
}
