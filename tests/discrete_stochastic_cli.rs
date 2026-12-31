//! E2E CLI tests for `RunConfig.decrement_mode`, `#646` replay provenance,
//! `inspect`, `run-scenarios`, `replay-run`, and non-binary initial `inforce`
//! refusal (`spec/discrete-stochastic-decrements/`, `#451` PR 3).

mod common;

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rips-engine"))
}

fn write_json(dir: &tempfile::TempDir, name: &str, v: &serde_json::Value) -> PathBuf {
    let p = dir.path().join(name);
    std::fs::write(&p, serde_json::to_string_pretty(v).unwrap()).unwrap();
    p
}

fn run_cmd(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(bin())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn rips-engine");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn completed_event(stdout: &str) -> Option<serde_json::Value> {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("run_completed"))
}

fn load_manifest(out_dir: &std::path::Path, run_id: &str) -> serde_json::Value {
    let p = out_dir.join("runs").join(format!("{run_id}.json"));
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn load_bundle(out_dir: &std::path::Path, run_id: &str) -> serde_json::Value {
    let p = out_dir
        .join("runs")
        .join(format!("{run_id}.replay"))
        .join("bundle.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn write_small_csv(dir: &tempfile::TempDir, name: &str, rows: &str) -> String {
    let p = dir.path().join(name);
    std::fs::write(&p, rows).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn cli_discrete_mode_manifest_replay_inspect_and_default_omission() {
    let tmp = tempfile::tempdir().unwrap();
    let data = common::synthetic_data_dir();
    let data_s = data.to_str().unwrap();
    let out = tempfile::tempdir().unwrap();
    let out_s = out.path().to_str().unwrap();

    let csv_ok = write_small_csv(
        &tmp,
        "ok.csv",
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,inforce\n\
         1,ul_standard,45,M,NS,100000,1.0\n\
         2,ul_standard,50,F,NS,200000,1.0\n",
    );
    let csv_frac = write_small_csv(
        &tmp,
        "frac.csv",
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,inforce\n\
         1,ul_standard,45,M,NS,100000,0.5\n\
         2,ul_standard,50,F,NS,200000,1.0\n",
    );

    // 1. DiscreteStochastic run -> manifest, execution_settings, random_streams, inspect, replay-run.
    let cfg_disc = write_json(
        &tmp,
        "disc.json",
        &serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_ok,
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "decrement_mode": { "mode": "discrete_stochastic", "seed": 451 }
        }),
    );
    let (ok, stdout, stderr) = run_cmd(&[
        "run",
        "--config",
        cfg_disc.to_str().unwrap(),
        "--data-dir",
        data_s,
        "--output-dir",
        out_s,
        "--dry-run",
        "--write-monthly-json",
    ]);
    assert!(ok, "discrete run failed:\n{stdout}\n{stderr}");
    let ev = completed_event(&stdout).expect("run_completed");
    let run_id = ev["run_id"].as_str().unwrap().to_string();
    let man = load_manifest(out.path(), &run_id);
    let want_mode = serde_json::json!({ "mode": "discrete_stochastic", "seed": 451 });
    assert_eq!(man["decrement_mode"], want_mode);
    assert_eq!(
        man["replay_provenance"]["execution_settings"]["decrement_mode"],
        want_mode
    );
    let bundle = load_bundle(out.path(), &run_id);
    let streams = bundle["random_streams"].as_array().unwrap();
    let ds = streams
        .iter()
        .find(|s| s["stream_id"] == "outer_discrete_decrements")
        .expect("outer_discrete_decrements stream");
    assert_eq!(ds["algorithm"], "sha256_53bit_le");
    assert_eq!(ds["seed"], 451);
    assert_eq!(ds["common_random_numbers"], false);

    // inspect surfaces decrement_mode.
    let (iok, istdout, istderr) =
        run_cmd(&["inspect", "--data-dir", data_s, "--output-dir", out_s]);
    assert!(iok, "inspect failed:\n{istderr}");
    let cat: serde_json::Value = serde_json::from_str(&istdout).unwrap();
    let rview = cat["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run_id)
        .expect("run in inspect");
    assert_eq!(rview["decrement_mode"], want_mode);

    // replay-run reproduces ExactReproduction.
    let (rok, rstdout, rstderr) = run_cmd(&[
        "replay-run",
        "--run-id",
        &run_id,
        "--output-dir",
        out_s,
        "--replay-run-id",
        "disc-replay",
    ]);
    assert!(rok, "replay-run failed:\n{rstdout}\n{rstderr}");
    let rman = load_manifest(out.path(), "disc-replay");
    assert_eq!(rman["replay_verification"]["outcome"], "exact_reproduction");

    // 2. run-scenarios carries decrement_mode into manifest and replay bundle.
    let cfg_sc = write_json(
        &tmp,
        "sc.json",
        &serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_ok,
            "projection_months": 3,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "decrement_mode": { "mode": "discrete_stochastic", "seed": 451 }
        }),
    );
    let (sok, sstdout, sstderr) = run_cmd(&[
        "run-scenarios",
        "--config",
        cfg_sc.to_str().unwrap(),
        "--scenario-dir",
        "scenarios/airg-sample",
        "--data-dir",
        data_s,
        "--output-dir",
        out_s,
        "--max-scenarios",
        "2",
    ]);
    assert!(sok, "run-scenarios failed:\n{sstdout}\n{sstderr}");
    let sev = completed_event(&sstdout).expect("scenarios run_completed");
    let srun_id = sev["run_id"].as_str().unwrap();
    let sman = load_manifest(out.path(), srun_id);
    assert_eq!(sman["decrement_mode"], want_mode);
    let sbundle = load_bundle(out.path(), srun_id);
    assert!(
        sbundle["random_streams"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["stream_id"] == "outer_discrete_decrements")
    );

    // 3. Non-binary initial inforce (0.5) is refused under discrete_stochastic with NO RunCompleted.
    let cfg_bad = write_json(
        &tmp,
        "bad.json",
        &serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_frac,
            "projection_months": 3,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "decrement_mode": { "mode": "discrete_stochastic", "seed": 451 }
        }),
    );
    let (bok, bstdout, bstderr) = run_cmd(&[
        "run",
        "--config",
        cfg_bad.to_str().unwrap(),
        "--data-dir",
        data_s,
        "--output-dir",
        out_s,
        "--dry-run",
    ]);
    assert!(
        !bok,
        "expected failure on inforce=0.5:\n{bstdout}\n{bstderr}"
    );
    assert!(completed_event(&bstdout).is_none());
    assert!(bstdout.contains("0.5") && bstdout.contains("discrete_stochastic"));

    // 4. Default omitted vs explicit expected_fractional both omit manifest/replay fields and match metrics.
    let mut metrics = Vec::new();
    for (name, extra) in [
        ("omit", serde_json::json!({})),
        (
            "explicit",
            serde_json::json!({ "decrement_mode": { "mode": "expected_fractional" } }),
        ),
    ] {
        let mut obj = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_frac,
            "projection_months": 3,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        });
        if let Some(m) = extra.as_object() {
            for (k, v) in m {
                obj[k] = v.clone();
            }
        }
        let cfg_p = write_json(&tmp, &format!("{name}.json"), &obj);
        let (ok, stdout, stderr) = run_cmd(&[
            "run",
            "--config",
            cfg_p.to_str().unwrap(),
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok, "{name} run failed:\n{stdout}\n{stderr}");
        let ev = completed_event(&stdout).expect("run_completed");
        let rid = ev["run_id"].as_str().unwrap();
        let m = load_manifest(out.path(), rid);
        assert!(m.get("decrement_mode").is_none());
        assert!(
            m["replay_provenance"]["execution_settings"]
                .get("decrement_mode")
                .is_none()
        );
        let b = load_bundle(out.path(), rid);
        assert!(
            b.get("random_streams")
                .and_then(|v| v.as_array())
                .is_none_or(|a| a
                    .iter()
                    .all(|s| s["stream_id"] != "outer_discrete_decrements"))
        );
        metrics.push(m["replay_provenance"]["output_summary"]["metrics"].clone());
    }
    assert_eq!(metrics[0], metrics[1]);

    // 5. Non-finite / out-of-range CSV inforce values fail loudly under default / expected_fractional mode.
    for (tag, val) in [("nan", "NaN"), ("neg", "-1"), ("gt1", "2")] {
        let bad_csv = write_small_csv(
            &tmp,
            &format!("bad_{tag}.csv"),
            &format!(
                "policy_id,product_id,issue_age,gender,risk_class,face_amount,inforce\n\
                 1,ul_standard,45,M,NS,100000,{val}\n"
            ),
        );
        let cfg_inv = write_json(
            &tmp,
            &format!("inv_{tag}.json"),
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": bad_csv,
                "projection_months": 3,
                "parallel": false,
                "premium_factor": 0.01,
                "products": ["ul_standard"]
            }),
        );
        let (ok, stdout, stderr) = run_cmd(&[
            "run",
            "--config",
            cfg_inv.to_str().unwrap(),
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
            "--dry-run",
        ]);
        assert!(
            !ok,
            "expected failure on inforce={val}:\n{stdout}\n{stderr}"
        );
        assert!(completed_event(&stdout).is_none());
    }

    // 6. Rust CLI rejects unexpected seed on expected_fractional and positional arrays (matching Go).
    for (tag, bad_mode) in [
        (
            "bad_seed",
            serde_json::json!({ "mode": "expected_fractional", "seed": 42 }),
        ),
        ("bad_array", serde_json::json!(["discrete_stochastic", 451])),
    ] {
        let cfg_bad_mode = write_json(
            &tmp,
            &format!("{tag}.json"),
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_ok,
                "projection_months": 3,
                "parallel": false,
                "premium_factor": 0.01,
                "products": ["ul_standard"],
                "decrement_mode": bad_mode
            }),
        );
        let (ok, stdout, stderr) = run_cmd(&[
            "run",
            "--config",
            cfg_bad_mode.to_str().unwrap(),
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
            "--dry-run",
        ]);
        assert!(
            !ok,
            "expected failure on {tag}={bad_mode}:\n{stdout}\n{stderr}"
        );
        assert!(completed_event(&stdout).is_none());
    }
}
