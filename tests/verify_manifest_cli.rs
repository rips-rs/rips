//! End-to-end CLI tests for `rips-engine verify-manifest` against real manifests
//! written by `run`, `run-dirsa`, and `run-scenarios`, plus tampered copies (`#860`, `#861`).

mod common;

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rips-engine"))
}

fn write_file(dir: &tempfile::TempDir, name: &str, contents: &str) -> PathBuf {
    let p = dir.path().join(name);
    std::fs::write(&p, contents).unwrap();
    p
}

fn run_cmd(args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(bin())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn rips-engine");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn completed_run_id(stdout: &str) -> String {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("run_completed"))
        .and_then(|v| v.get("run_id").and_then(|r| r.as_str()).map(String::from))
        .expect("expected run_completed event with run_id")
}

fn verify_manifest(
    path: &std::path::Path,
    expected_run_id: &str,
) -> (Option<i32>, serde_json::Value, String) {
    let (code, stdout, stderr) = run_cmd(&[
        "verify-manifest",
        "--manifest",
        path.to_str().unwrap(),
        "--expected-run-id",
        expected_run_id,
    ]);
    let lines: Vec<&str> = stdout.lines().collect();
    let parsed = if lines.len() == 1 {
        serde_json::from_str(lines[0]).unwrap_or_else(|e| {
            panic!("verify-manifest stdout line not valid JSON ({e}): {stdout}")
        })
    } else {
        serde_json::Value::Null
    };
    (code, parsed, stderr)
}

#[test]
fn verify_manifest_accepts_real_run_dirsa_scenarios_and_rejects_tampers() {
    let tmp = tempfile::tempdir().unwrap();
    let data = common::synthetic_data_dir();
    let data_s = data.to_str().unwrap();
    let out = tempfile::tempdir().unwrap();
    let out_s = out.path().to_str().unwrap();

    let csv = write_file(
        &tmp,
        "contracts.csv",
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,inforce\n\
         1,ul_standard,45,M,NS,100000,1.0\n\
         2,ul_standard,50,F,NS,200000,1.0\n",
    );
    let csv_s = csv.to_str().unwrap();

    // 1. Real `run`
    let cfg_run = write_file(
        &tmp,
        "run.json",
        &serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_s,
            "projection_months": 3,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        })
        .to_string(),
    );
    let (code, stdout, stderr) = run_cmd(&[
        "run",
        "--config",
        cfg_run.to_str().unwrap(),
        "--data-dir",
        data_s,
        "--output-dir",
        out_s,
        "--dry-run",
        "--write-monthly-json",
    ]);
    assert_eq!(code, Some(0), "run failed:\n{stdout}\n{stderr}");
    let run_id = completed_run_id(&stdout);
    let run_manifest = out.path().join("runs").join(format!("{run_id}.json"));
    let (vcode, verdict, vstderr) = verify_manifest(&run_manifest, &run_id);
    assert_eq!(
        vcode,
        Some(0),
        "verify-manifest rejected real `run` manifest:\nverdict={verdict}\nstderr={vstderr}"
    );
    assert_eq!(verdict["ok"], true);
    assert_eq!(verdict["run_id"], run_id);

    // 2. Real `run-dirsa`
    let cfg_dirsa = write_file(
        &tmp,
        "dirsa.json",
        &serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_s,
            "projection_months": 3,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "dirsa": {
                "baseline_curve": "treasury_20251231",
                "shocks": [
                    { "label": "base", "shifts": { "12": 0.0, "120": 0.0 } },
                    { "label": "up100", "shifts": { "12": 0.01, "120": 0.01 } }
                ]
            }
        })
        .to_string(),
    );
    let (code, stdout, stderr) = run_cmd(&[
        "run-dirsa",
        "--config",
        cfg_dirsa.to_str().unwrap(),
        "--data-dir",
        data_s,
        "--output-dir",
        out_s,
    ]);
    assert_eq!(code, Some(0), "run-dirsa failed:\n{stdout}\n{stderr}");
    let dirsa_id = completed_run_id(&stdout);
    let dirsa_manifest = out.path().join("runs").join(format!("{dirsa_id}.json"));
    let (vcode, verdict, vstderr) = verify_manifest(&dirsa_manifest, &dirsa_id);
    assert_eq!(
        vcode,
        Some(0),
        "verify-manifest rejected real `run-dirsa` manifest:\nverdict={verdict}\nstderr={vstderr}"
    );
    assert_eq!(verdict["ok"], true);
    assert_eq!(verdict["scenario_coverage_expected"], 2);

    // 3. Real `run-scenarios`
    let cfg_sc = write_file(
        &tmp,
        "scenarios.json",
        &serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_s,
            "projection_months": 3,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        })
        .to_string(),
    );
    let (code, stdout, stderr) = run_cmd(&[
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
    assert_eq!(code, Some(0), "run-scenarios failed:\n{stdout}\n{stderr}");
    let sc_id = completed_run_id(&stdout);
    let sc_manifest = out.path().join("runs").join(format!("{sc_id}.json"));
    let (vcode, verdict, vstderr) = verify_manifest(&sc_manifest, &sc_id);
    assert_eq!(
        vcode,
        Some(0),
        "verify-manifest rejected real `run-scenarios` manifest:\nverdict={verdict}\nstderr={vstderr}"
    );
    assert_eq!(verdict["ok"], true);
    assert_eq!(verdict["scenario_coverage_expected"], 2);

    // 4. Tampered copies of the real `run` manifest.
    let raw = std::fs::read_to_string(&run_manifest).unwrap();
    let base: serde_json::Value = serde_json::from_str(&raw).unwrap();

    // 4a. retried_ids=["1"] vs [1] (PR #859 Round 11)
    let mut t_retry = base.clone();
    t_retry["policy_coverage"]["run"]["total_attempts_received"] = serde_json::json!(3);
    t_retry["policy_coverage"]["run"]["retry_count"] = serde_json::json!(1);
    t_retry["policy_coverage"]["run"]["retried_ids"] = serde_json::json!(["1"]);
    let first_block = t_retry["policy_coverage"]["by_block"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    t_retry["policy_coverage"]["by_block"][&first_block]["total_attempts_received"] =
        serde_json::json!(3);
    t_retry["policy_coverage"]["by_block"][&first_block]["retry_count"] = serde_json::json!(1);
    t_retry["policy_coverage"]["by_block"][&first_block]["retried_ids"] = serde_json::json!([1]);
    let p_retry = write_file(&tmp, "t_retry.json", &t_retry.to_string());
    let (c, v, _) = verify_manifest(&p_retry, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4b. String scenario ID
    let mut t_sc = base.clone();
    t_sc["scenario_coverage"]["total_attempts_received"] = serde_json::json!(2);
    t_sc["scenario_coverage"]["retry_count"] = serde_json::json!(1);
    t_sc["scenario_coverage"]["retried_ids"] = serde_json::json!(["0"]);
    let p_sc = write_file(&tmp, "t_sc.json", &t_sc.to_string());
    let (c, v, _) = verify_manifest(&p_sc, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4c. Duplicate publication_status
    let dup_raw = raw.replacen(
        "\"publication_status\":",
        "\"publication_status\": \"blocked\", \"publication_status\":",
        1,
    );
    let p_dup = write_file(&tmp, "t_dup.json", &dup_raw);
    let (c, v, _) = verify_manifest(&p_dup, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4d. Unicode alias publication_ſtatus
    let alias_raw = raw.replacen(
        "\"publication_status\":",
        "\"publication_ſtatus\": \"blocked\", \"publication_status\":",
        1,
    );
    let p_alias = write_file(&tmp, "t_alias.json", &alias_raw);
    let (c, v, _) = verify_manifest(&p_alias, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4e. Null control_report.summary
    let mut t_null = base.clone();
    t_null["control_report"]["summary"] = serde_json::Value::Null;
    let p_null = write_file(&tmp, "t_null.json", &t_null.to_string());
    let (c, v, _) = verify_manifest(&p_null, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4f. accounting_verification.acc01_passed=false or omitted while ACC-01=passed
    if base.get("accounting_verification").is_some() {
        let mut t_acc = base.clone();
        t_acc["accounting_verification"]["acc01_passed"] = serde_json::json!(false);
        let p_acc = write_file(&tmp, "t_acc.json", &t_acc.to_string());
        let (c, v, _) = verify_manifest(&p_acc, &run_id);
        assert_eq!(c, Some(1));
        assert_eq!(v["ok"], false);
        let reason = v["reason"].as_str().unwrap_or("");
        assert!(
            reason.contains("ACC-01") || reason.contains("accounting_verification"),
            "{v}"
        );

        let mut t_no_acc = base.clone();
        t_no_acc
            .as_object_mut()
            .unwrap()
            .remove("accounting_verification");
        let p_no_acc = write_file(&tmp, "t_no_acc.json", &t_no_acc.to_string());
        let (c, v, _) = verify_manifest(&p_no_acc, &run_id);
        assert_eq!(c, Some(1));
        assert_eq!(v["ok"], false);
    }

    // 4g. Unknown key inside internally-tagged control_report.evaluations[0].outcome
    let mut t_out = base.clone();
    t_out["control_report"]["evaluations"][0]["outcome"]["extra"] = serde_json::json!(1);
    let p_out = write_file(&tmp, "t_out.json", &t_out.to_string());
    let (c, v, _) = verify_manifest(&p_out, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h. Stage 4 regression checks on the real 2-policy `run` manifest.
    let mut t_cat = base.clone();
    let qlt01 = t_cat["control_report"]["evaluations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["control_id"] == "QLT-01")
        .unwrap()
        .clone();
    t_cat["control_report"] = serde_json::json!({
        "catalog_version": "bogus",
        "catalog_hash": "deadbeef",
        "summary": {
            "total_due": 1, "passed_count": 1, "failed_count": 0, "warning_count": 0,
            "not_applicable_count": 0, "not_evaluated_count": 0,
            "failed_required_count": 0, "not_evaluated_required_count": 0,
            "applicable_count": 1, "executed_applicable_count": 1,
            "passed_of_total_ratio": 1.0, "executed_of_applicable_ratio": 1.0
        },
        "advisory_disclosures": [],
        "evaluations": [qlt01]
    });
    t_cat["publication_status"] = serde_json::json!("eligible");
    let p_cat = write_file(&tmp, "t_cat.json", &t_cat.to_string());
    let (c, v, _) = verify_manifest(&p_cat, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    if base.get("accounting_verification").is_some() {
        let mut t_junk_acc = base.clone();
        t_junk_acc["accounting_verification"]["junk"] = serde_json::json!(1);
        let p_junk_acc = write_file(&tmp, "t_junk_acc.json", &t_junk_acc.to_string());
        let (c, v, _) = verify_manifest(&p_junk_acc, &run_id);
        assert_eq!(c, Some(1));
        assert_eq!(v["ok"], false);
    }

    if base.get("assumption_dispositions").is_some() {
        let mut t_junk_asm = base.clone();
        t_junk_asm["assumption_dispositions"]["junk"] = serde_json::json!(1);
        let p_junk_asm = write_file(&tmp, "t_junk_asm.json", &t_junk_asm.to_string());
        let (c, v, _) = verify_manifest(&p_junk_asm, &run_id);
        assert_eq!(c, Some(1));
        assert_eq!(v["ok"], false);
    }

    if base.get("resolved_valuation_rules").is_some() {
        let mut t_val = base.clone();
        t_val["resolved_valuation_rules"] = serde_json::json!({ "fake": {} });
        let p_val = write_file(&tmp, "t_val.json", &t_val.to_string());
        let (c, v, _) = verify_manifest(&p_val, &run_id);
        assert_eq!(c, Some(1));
        assert_eq!(v["ok"], false);
    }

    let mut t_noblk = base.clone();
    t_noblk["policy_coverage"]["by_block"] = serde_json::json!({});
    t_noblk["blocks_processed"] = serde_json::json!(0);
    let p_noblk = write_file(&tmp, "t_noblk.json", &t_noblk.to_string());
    let (c, v, _) = verify_manifest(&p_noblk, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h2. Stage 4 Round 2 regressions: warning downgrade, AV-01..03 NA bypass, root unknown key.
    let recompute_summary = |cr: &mut serde_json::Value| {
        let evals = cr["evaluations"].as_array().unwrap();
        let (mut p, mut f, mut w, mut na, mut ne, mut fr, mut ner) = (0, 0, 0, 0, 0, 0, 0);
        let mut adv = Vec::new();
        for ev in evals {
            let req = ev["severity"] == "required";
            match ev["outcome"]["state"].as_str().unwrap() {
                "passed" => p += 1,
                "failed" => {
                    f += 1;
                    if req {
                        fr += 1;
                    } else {
                        adv.push(serde_json::json!("advisory"));
                    }
                }
                "warning" => {
                    w += 1;
                    adv.push(serde_json::json!("warning"));
                }
                "not_applicable" => na += 1,
                "not_evaluated" => {
                    ne += 1;
                    if req {
                        ner += 1;
                    }
                }
                _ => {}
            }
        }
        let total = evals.len();
        let app = total - na;
        let exec = app - ne;
        cr["advisory_disclosures"] = serde_json::Value::Array(adv);
        cr["summary"] = serde_json::json!({
            "total_due": total, "passed_count": p, "failed_count": f, "warning_count": w,
            "not_applicable_count": na, "not_evaluated_count": ne,
            "failed_required_count": fr, "not_evaluated_required_count": ner,
            "applicable_count": app, "executed_applicable_count": exec,
            "passed_of_total_ratio": p as f64 / total as f64,
            "executed_of_applicable_ratio": if app > 0 { exec as f64 / app as f64 } else { 0.0 },
        });
    };

    let mut t_warn = base.clone();
    t_warn["contract_value_verification"]["av01_passed"] = serde_json::json!(false);
    t_warn["contract_value_verification"]["av03_passed"] = serde_json::json!(false);
    for ev in t_warn["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        match ev["control_id"].as_str() {
            Some("AV-01" | "AV-03") => {
                ev["outcome"] = serde_json::json!({ "state": "warning", "reason": "downgraded" });
            }
            Some("CTL-03") => ev["outcome"] = serde_json::json!({ "state": "passed" }),
            _ => {}
        }
    }
    recompute_summary(&mut t_warn["control_report"]);
    t_warn["publication_status"] = serde_json::json!("eligible_with_disclosures");
    let p_warn = write_file(&tmp, "t_warn.json", &t_warn.to_string());
    let (c, v, _) = verify_manifest(&p_warn, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    let mut t_na = base.clone();
    t_na.as_object_mut()
        .unwrap()
        .remove("contract_value_verification");
    for ev in t_na["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        match ev["control_id"].as_str() {
            Some("AV-01" | "AV-02" | "AV-03") => {
                ev["outcome"] =
                    serde_json::json!({ "state": "not_applicable", "reason": "excluded" });
            }
            Some("CTL-03") => ev["outcome"] = serde_json::json!({ "state": "passed" }),
            _ => {}
        }
    }
    recompute_summary(&mut t_na["control_report"]);
    t_na["publication_status"] = serde_json::json!("eligible");
    let p_na = write_file(&tmp, "t_na.json", &t_na.to_string());
    let (c, v, _) = verify_manifest(&p_na, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    let mut t_root_junk = base.clone();
    t_root_junk["junk"] = serde_json::json!(1);
    let p_rj = write_file(&tmp, "t_root_junk.json", &t_root_junk.to_string());
    let (c, v, _) = verify_manifest(&p_rj, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h3. Stage 4 Round 3 regressions: contradictory AV backing evidence / cohort bias.
    let av_exc = serde_json::json!({
        "scenario_id": 0, "block_id": "blk_a", "month": 1, "policy_id": "1",
        "balance_id": "account_value", "kind": "roll_forward_mismatch",
        "expected": 100.0, "actual": 99.0, "abs_diff": 1.0, "reason": "mismatch"
    });
    let mut t_av_contra = base.clone();
    t_av_contra["contract_value_verification"]["av01_passed"] = serde_json::json!(true);
    t_av_contra["contract_value_verification"]["av03_passed"] = serde_json::json!(true);
    t_av_contra["contract_value_verification"]["total_exception_count"] = serde_json::json!(1);
    t_av_contra["contract_value_verification"]["exception_counts_by_kind"] =
        serde_json::json!({ "roll_forward_mismatch": 1 });
    t_av_contra["contract_value_verification"]["exceptions"] = serde_json::json!([av_exc.clone()]);
    t_av_contra["contract_value_verification"]["first_differing_event"] = av_exc;
    for ev in t_av_contra["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        if matches!(
            ev["control_id"].as_str(),
            Some("AV-01" | "AV-03" | "CTL-03")
        ) {
            ev["outcome"] = serde_json::json!({ "state": "passed" });
        }
    }
    recompute_summary(&mut t_av_contra["control_report"]);
    t_av_contra["publication_status"] = serde_json::json!("eligible");
    let p_avc = write_file(&tmp, "t_av_contra.json", &t_av_contra.to_string());
    let (c, v, _) = verify_manifest(&p_avc, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    let mut t_av_bias = base.clone();
    t_av_bias["contract_value_verification"]["av03_passed"] = serde_json::json!(true);
    t_av_bias["contract_value_verification"]["cohort_bias"]["materiality_breached"] =
        serde_json::json!(true);
    let p_avb = write_file(&tmp, "t_av_bias.json", &t_av_bias.to_string());
    let (c, v, _) = verify_manifest(&p_avb, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h4. Stage 4 Round 4 regressions: individual_failures > total_exception_count & truncated kind bypass.
    let mut t_av_ind = base.clone();
    let av = &mut t_av_ind["contract_value_verification"];
    av["total_exception_count"] = serde_json::json!(0);
    av["exceptions_truncated"] = serde_json::json!(false);
    av["exception_counts_by_kind"] = serde_json::json!({});
    av["exceptions"] = serde_json::json!([]);
    av.as_object_mut().unwrap().remove("first_differing_event");
    av["av01_passed"] = serde_json::json!(true);
    av["av03_passed"] = serde_json::json!(true);
    let cb = &mut av["cohort_bias"];
    cb["sample_size"] = serde_json::json!(6);
    cb["positive_count"] = serde_json::json!(5);
    cb["negative_count"] = serde_json::json!(0);
    cb["zero_count"] = serde_json::json!(1);
    cb["individual_failures"] = serde_json::json!(5);
    cb["max_abs_error"] = serde_json::json!(1.0);
    cb["signed_aggregate_diff"] = serde_json::json!(5.0);
    cb["abs_aggregate_diff"] = serde_json::json!(5.0);
    cb["materiality_breached"] = serde_json::json!(false);
    cb.as_object_mut().unwrap().remove("breach_reasons");
    for ev in t_av_ind["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        if matches!(
            ev["control_id"].as_str(),
            Some("AV-01" | "AV-03" | "CTL-03")
        ) {
            ev["outcome"] = serde_json::json!({ "state": "passed" });
        }
    }
    recompute_summary(&mut t_av_ind["control_report"]);
    t_av_ind["publication_status"] = serde_json::json!("eligible");
    let p_avi = write_file(&tmp, "t_av_ind.json", &t_av_ind.to_string());
    let (c, v, _) = verify_manifest(&p_avi, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    let mut t_av_trunc = base.clone();
    let tr_exc = serde_json::json!({
        "scenario_id": 0, "block_id": "blk_a", "month": 1, "policy_id": "1",
        "balance_id": "account_value", "kind": "roll_forward_mismatch",
        "expected": 100.0, "actual": 99.0, "abs_diff": 1.0, "reason": "mismatch"
    });
    let avt = &mut t_av_trunc["contract_value_verification"];
    avt["exceptions_truncated"] = serde_json::json!(true);
    avt["total_exception_count"] = serde_json::json!(11);
    avt["exception_counts_by_kind"] = serde_json::json!({ "continuity_gap": 11 });
    avt["exceptions"] = serde_json::json!([tr_exc.clone()]);
    avt["first_differing_event"] = tr_exc;
    let p_avt = write_file(&tmp, "t_av_trunc.json", &t_av_trunc.to_string());
    let (c, v, _) = verify_manifest(&p_avt, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h5. Stage 4 Round 5 regressions:
    // (a) Cleared AV exceptions/abs_aggregate_diff while signed_aggregate_rel & mean_signed_bias still breach.
    let mut t_av_mat = base.clone();
    let avm = &mut t_av_mat["contract_value_verification"];
    avm["total_exception_count"] = serde_json::json!(0);
    avm["exceptions_truncated"] = serde_json::json!(false);
    avm["exception_counts_by_kind"] = serde_json::json!({});
    avm["exceptions"] = serde_json::json!([]);
    avm.as_object_mut().unwrap().remove("first_differing_event");
    avm["av01_passed"] = serde_json::json!(true);
    avm["av03_passed"] = serde_json::json!(true);
    let cbm = &mut avm["cohort_bias"];
    cbm["individual_failures"] = serde_json::json!(0);
    cbm["signed_aggregate_diff"] = serde_json::json!(0.0001);
    cbm["abs_aggregate_diff"] = serde_json::json!(0.0001);
    cbm["signed_aggregate_rel"] = serde_json::json!(0.007603936);
    cbm["mean_signed_bias"] = serde_json::json!(0.22548356);
    cbm["materiality_breached"] = serde_json::json!(false);
    cbm["breach_reasons"] = serde_json::json!([]);
    for ev in t_av_mat["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        if matches!(
            ev["control_id"].as_str(),
            Some("AV-01" | "AV-03" | "CTL-03")
        ) {
            ev["outcome"] = serde_json::json!({ "state": "passed" });
        }
    }
    recompute_summary(&mut t_av_mat["control_report"]);
    t_av_mat["publication_status"] = serde_json::json!("eligible");
    let p_avm = write_file(&tmp, "t_av_mat.json", &t_av_mat.to_string());
    let (c, v, _) = verify_manifest(&p_avm, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // (b) Reclassify AV roll_forward_mismatch exceptions as continuity_gap (AV-02) while retaining individual_failures=5.
    let mut t_av_reclass = base.clone();
    let avr = &mut t_av_reclass["contract_value_verification"];
    let mut reclassified_count = 0usize;
    if let Some(arr) = avr["exceptions"].as_array_mut() {
        for e in arr.iter_mut() {
            if e["kind"] == "roll_forward_mismatch" {
                e["kind"] = serde_json::json!("continuity_gap");
                reclassified_count += 1;
            }
        }
    }
    let total_exc = avr["total_exception_count"].as_u64().unwrap_or(0) as usize;
    let keep_count = reclassified_count.max(total_exc).max(5);
    if total_exc == 0 {
        let cg = serde_json::json!({
            "scenario_id": 0, "block_id": "blk_a", "month": 1, "policy_id": "1",
            "balance_id": "account_value", "kind": "continuity_gap",
            "expected": 100.0, "actual": 99.0, "abs_diff": 1.0, "reason": "gap"
        });
        avr["exceptions"] =
            serde_json::json!([cg.clone(), cg.clone(), cg.clone(), cg.clone(), cg.clone()]);
        avr["first_differing_event"] = cg;
        avr["total_exception_count"] = serde_json::json!(5);
        avr["exceptions_truncated"] = serde_json::json!(false);
    } else if let Some(first) = avr["first_differing_event"].as_object_mut() {
        first.insert("kind".to_string(), serde_json::json!("continuity_gap"));
    }
    avr["exception_counts_by_kind"] = serde_json::json!({ "continuity_gap": keep_count });
    avr["av01_passed"] = serde_json::json!(true);
    avr["av02_passed"] = serde_json::json!(false);
    avr["cohort_bias"]["individual_failures"] = serde_json::json!(5);
    for ev in t_av_reclass["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        if ev["control_id"].as_str() == Some("AV-01") {
            ev["outcome"] = serde_json::json!({ "state": "passed" });
        } else if ev["control_id"].as_str() == Some("AV-02") {
            ev["outcome"] = serde_json::json!({ "state": "failed", "reason": "reclassified" });
        }
    }
    recompute_summary(&mut t_av_reclass["control_report"]);
    let p_avr = write_file(&tmp, "t_av_reclass.json", &t_av_reclass.to_string());
    let (c, v, _) = verify_manifest(&p_avr, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h6. Stage 4 Round 6 regression: same-sign positive errors cannot sum below max_abs_error.
    let mut t_av_r6 = base.clone();
    let av6 = &mut t_av_r6["contract_value_verification"];
    av6["total_exception_count"] = serde_json::json!(0);
    av6["exceptions_truncated"] = serde_json::json!(false);
    av6["exception_counts_by_kind"] = serde_json::json!({});
    av6["exceptions"] = serde_json::json!([]);
    av6.as_object_mut().unwrap().remove("first_differing_event");
    if let Some(scopes) = av6["block_scopes"].as_array_mut() {
        for s in scopes {
            s["exception_count"] = serde_json::json!(0);
        }
    }
    av6["av01_passed"] = serde_json::json!(true);
    av6["av03_passed"] = serde_json::json!(true);
    let cb6 = &mut av6["cohort_bias"];
    cb6["sample_size"] = serde_json::json!(6);
    cb6["positive_count"] = serde_json::json!(6);
    cb6["negative_count"] = serde_json::json!(0);
    cb6["zero_count"] = serde_json::json!(0);
    cb6["max_abs_error"] = serde_json::json!(0.6908197413084949);
    cb6["individual_failures"] = serde_json::json!(0);
    cb6["signed_aggregate_diff"] = serde_json::json!(1e-10);
    cb6["abs_aggregate_diff"] = serde_json::json!(1e-10);
    cb6["signed_aggregate_rel"] = serde_json::json!(1e-10);
    cb6["mean_signed_bias"] = serde_json::json!(1e-10 / 6.0);
    cb6["materiality_breached"] = serde_json::json!(false);
    cb6["breach_reasons"] = serde_json::json!([]);
    for ev in t_av_r6["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        if matches!(
            ev["control_id"].as_str(),
            Some("AV-01" | "AV-03" | "CTL-03")
        ) {
            ev["outcome"] = serde_json::json!({ "state": "passed" });
        }
    }
    recompute_summary(&mut t_av_r6["control_report"]);
    t_av_r6["publication_status"] = serde_json::json!("eligible");
    let p_av6 = write_file(&tmp, "t_av_r6.json", &t_av_r6.to_string());
    let (c, v, _) = verify_manifest(&p_av6, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h7. Stage 4 Round 7 regression: zeroed AV cohort_bias (sample_size=0) with retained account-value evidence.
    let mut t_av_r7 = base.clone();
    let av7 = &mut t_av_r7["contract_value_verification"];
    av7["total_exception_count"] = serde_json::json!(0);
    av7["exceptions_truncated"] = serde_json::json!(false);
    av7["exception_counts_by_kind"] = serde_json::json!({});
    av7["exceptions"] = serde_json::json!([]);
    av7.as_object_mut().unwrap().remove("first_differing_event");
    if let Some(scopes) = av7["block_scopes"].as_array_mut() {
        for s in scopes {
            s["exception_count"] = serde_json::json!(0);
        }
    }
    av7["av01_passed"] = serde_json::json!(true);
    av7["av03_passed"] = serde_json::json!(true);
    let cb7 = &mut av7["cohort_bias"];
    cb7["sample_size"] = serde_json::json!(0);
    cb7["positive_count"] = serde_json::json!(0);
    cb7["negative_count"] = serde_json::json!(0);
    cb7["zero_count"] = serde_json::json!(0);
    cb7["max_abs_error"] = serde_json::json!(0.0);
    cb7["p50_abs_error"] = serde_json::json!(0.0);
    cb7["p95_abs_error"] = serde_json::json!(0.0);
    cb7["p99_abs_error"] = serde_json::json!(0.0);
    cb7["individual_failures"] = serde_json::json!(0);
    cb7["signed_aggregate_diff"] = serde_json::json!(0.0);
    cb7["abs_aggregate_diff"] = serde_json::json!(0.0);
    cb7["signed_aggregate_rel"] = serde_json::json!(0.0);
    cb7["mean_signed_bias"] = serde_json::json!(0.0);
    cb7["materiality_breached"] = serde_json::json!(false);
    cb7["breach_reasons"] = serde_json::json!([]);
    cb7.as_object_mut().unwrap().remove("worst_record_id");
    for ev in t_av_r7["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        if matches!(
            ev["control_id"].as_str(),
            Some("AV-01" | "AV-03" | "CTL-03")
        ) {
            ev["outcome"] = serde_json::json!({ "state": "passed" });
        }
    }
    recompute_summary(&mut t_av_r7["control_report"]);
    t_av_r7["publication_status"] = serde_json::json!("eligible");
    let p_av7 = write_file(&tmp, "t_av_r7.json", &t_av_r7.to_string());
    let (c, v, _) = verify_manifest(&p_av7, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h8. Stage 4 Round 8 regression: sample_size=1, zero_count=1 with retained policy_month_count=6 and abs_residual_sum.
    let mut t_av_r8 = t_av_r7.clone();
    let cb8 = &mut t_av_r8["contract_value_verification"]["cohort_bias"];
    cb8["sample_size"] = serde_json::json!(1);
    cb8["zero_count"] = serde_json::json!(1);
    let p_av8 = write_file(&tmp, "t_av_r8.json", &t_av_r8.to_string());
    let (c, v, _) = verify_manifest(&p_av8, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h9. Stage 4 Round 9 regression: nonzero closing_policy_loans_sum must not bypass Round 8 checks.
    let mut t_av_r9 = t_av_r8.clone();
    t_av_r9["contract_value_verification"]["block_scopes"][0]["closing_policy_loans_sum"] =
        serde_json::json!(1.0);
    let p_av9 = write_file(&tmp, "t_av_r9.json", &t_av_r9.to_string());
    let (c, v, _) = verify_manifest(&p_av9, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h10a. Stage 4 Round 10 / Stage 5 Blocker 1: AV policy_month_count inflated past POP.
    let mut t_av_r10a = t_av_r9.clone();
    t_av_r10a["contract_value_verification"]["policy_month_count"] =
        serde_json::json!(1_000_000_000);
    t_av_r10a["contract_value_verification"]["block_scopes"][0]["policy_month_count"] =
        serde_json::json!(1_000_000_000);
    t_av_r10a["contract_value_verification"]["block_scopes"][0]["account_observations_checked"] =
        serde_json::json!(1_000_000_000);
    t_av_r10a["contract_value_verification"]["cohort_bias"]["sample_size"] =
        serde_json::json!(1_000_000_000);
    t_av_r10a["contract_value_verification"]["cohort_bias"]["zero_count"] =
        serde_json::json!(1_000_000_000);
    let p_av10a = write_file(&tmp, "t_av_r10a.json", &t_av_r10a.to_string());
    let (c, v, _) = verify_manifest(&p_av10a, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h10b. Stage 4 Round 10 / Stage 5 Blocker 2: inflated loan balance bypass rejected.
    let mut t_av_r10b = t_av_r9.clone();
    t_av_r10b["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(6);
    t_av_r10b["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(6);
    t_av_r10b["contract_value_verification"]["block_scopes"][0]["closing_policy_loans_sum"] =
        serde_json::json!(1e12);
    let p_av10b = write_file(&tmp, "t_av_r10b.json", &t_av_r10b.to_string());
    let (c, v, _) = verify_manifest(&p_av10b, &run_id);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h11. Stage 5 Blocker: hollow zero policy-month POP/AV reports on completed run rejected.
    let zero_cb = serde_json::json!({
        "cohort_id": "all", "sample_size": 0,
        "max_abs_error": 0.0, "p50_abs_error": 0.0, "p95_abs_error": 0.0, "p99_abs_error": 0.0,
        "signed_aggregate_diff": 0.0, "abs_aggregate_diff": 0.0, "signed_aggregate_rel": 0.0,
        "mean_signed_bias": 0.0, "positive_count": 0, "negative_count": 0, "zero_count": 0,
        "individual_failures": 0, "materiality_breached": false
    });
    let mut t_hollow_pop_av = base.clone();
    let hp = &mut t_hollow_pop_av["population_verification"];
    hp["portfolio"]["policy_month_count"] = serde_json::json!(0);
    hp["portfolio"]["expected_eom_sum"] = serde_json::json!(0.0);
    hp["portfolio"]["observed_eom_sum"] = serde_json::json!(0.0);
    hp["scenarios"] = serde_json::json!([]);
    hp["blocks"] = serde_json::json!([]);
    hp["block_months"] = serde_json::json!([]);
    hp["cohort_bias"] = zero_cb.clone();
    hp["total_exception_count"] = serde_json::json!(0);
    hp["exceptions_truncated"] = serde_json::json!(false);
    hp["exception_counts_by_kind"] = serde_json::json!({});
    hp["exceptions"] = serde_json::json!([]);
    hp.as_object_mut().unwrap().remove("first_differing_event");
    hp["pop01_passed"] = serde_json::json!(true);
    hp["pop02_passed"] = serde_json::json!(true);
    hp["pop03_passed"] = serde_json::json!(true);
    let ha = &mut t_hollow_pop_av["contract_value_verification"];
    ha["applicable_policies_checked"] = serde_json::json!(0);
    ha["policy_month_count"] = serde_json::json!(0);
    ha["block_scopes"] = serde_json::json!([]);
    ha["cohort_bias"] = zero_cb;
    ha["total_exception_count"] = serde_json::json!(0);
    ha["exceptions_truncated"] = serde_json::json!(false);
    ha["exception_counts_by_kind"] = serde_json::json!({});
    ha["exceptions"] = serde_json::json!([]);
    ha.as_object_mut().unwrap().remove("first_differing_event");
    ha["av01_passed"] = serde_json::json!(true);
    ha["av02_passed"] = serde_json::json!(true);
    ha["av03_passed"] = serde_json::json!(true);
    for ev in t_hollow_pop_av["control_report"]["evaluations"]
        .as_array_mut()
        .unwrap()
    {
        if matches!(
            ev["control_id"].as_str(),
            Some("POP-01" | "POP-02" | "POP-03" | "AV-01" | "AV-02" | "AV-03" | "CTL-03")
        ) {
            ev["outcome"] = serde_json::json!({ "state": "passed" });
        }
    }
    recompute_summary(&mut t_hollow_pop_av["control_report"]);
    t_hollow_pop_av["publication_status"] = serde_json::json!("eligible");
    let p_hollow = write_file(&tmp, "t_hollow_pop_av.json", &t_hollow_pop_av.to_string());
    let (c, v, _) = verify_manifest(&p_hollow, &run_id);
    assert_eq!(c, Some(1), "expected rejection for hollow POP/AV: {v}");
    assert_eq!(v["ok"], false);

    // 4i. Swapped --expected-run-id
    let (c, v, _) = verify_manifest(&run_manifest, "99999999-2222-4333-8444-555555555555");
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 4h. Directory path instead of regular file -> exit 2
    let (c, _, _) = verify_manifest(out.path(), &run_id);
    assert_eq!(c, Some(2));

    // 4i. Invalid --expected-run-id UUID -> exit 2
    let (c, _, _) = verify_manifest(&run_manifest, "not-a-uuid");
    assert_eq!(c, Some(2));
}

#[test]
fn verify_manifest_accepts_real_policy_loan_manifests() {
    let tmp = tempfile::tempdir().unwrap();
    let data = common::synthetic_data_dir();
    let data_s = data.to_str().unwrap();

    // 1. Full mixed-product policy_loans_block.json (WL loan-only + ISWL + PAR_WL).
    let plb_cfg_path = data.join("configs/policy_loans_block.json");
    let plb_cfg_s = plb_cfg_path.to_str().unwrap();
    let out_plb = tempfile::tempdir().unwrap();
    let (code, stdout, stderr) = run_cmd(&[
        "run",
        "--config",
        plb_cfg_s,
        "--data-dir",
        data_s,
        "--output-dir",
        out_plb.path().to_str().unwrap(),
        "--dry-run",
        "--write-monthly-json",
    ]);
    assert_eq!(code, Some(0), "policy_loans_block failed: {stderr}");
    let run_id = completed_run_id(&stdout);
    let manifest_path = out_plb.path().join("runs").join(format!("{run_id}.json"));
    let (c, v, err) = verify_manifest(&manifest_path, &run_id);
    assert_eq!(c, Some(0), "policy_loans_block rejected: {v} {err}");
    assert_eq!(v["ok"], true);
    assert_eq!(v["publication_status"], "eligible");

    // Stage 4 Round 13: dual-account ISWL observations must not be dropped (126 -> 78 or 125).
    let plb_raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    for (bad_n, bad_zero) in [(78, 10), (125, 57)] {
        let mut tampered = plb_raw.clone();
        tampered["contract_value_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(bad_n);
        tampered["contract_value_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(bad_zero);
        let tp = write_file(
            &tmp,
            &format!("plb_drop_{bad_n}.json"),
            &tampered.to_string(),
        );
        let (c, v, _) = verify_manifest(&tp, &run_id);
        assert_eq!(c, Some(1), "expected rejection for sample_size={bad_n}");
        assert_eq!(v["ok"], false);
    }

    // Stage 4 Round 15: duplicate AV block_id concealing missing ISWL_NP_LOAN evidence.
    let mut plb_dup_blk = plb_raw.clone();
    assert_eq!(
        plb_dup_blk["contract_value_verification"]["block_scopes"][0]["block_id"],
        serde_json::json!("ISWL_NP_LOAN")
    );
    plb_dup_blk["contract_value_verification"]["block_scopes"][0]["block_id"] =
        serde_json::json!("PAR_WL_DEMO_LOAN");
    let tp_dup_blk = write_file(&tmp, "plb_dup_blk.json", &plb_dup_blk.to_string());
    let (c, v, _) = verify_manifest(&tp_dup_blk, &run_id);
    assert_eq!(c, Some(1), "expected rejection for duplicate AV block: {v}");
    assert_eq!(v["ok"], false);

    // Stage 4 Round 15: shift 1 policy-month between ISWL_NP_LOAN and PAR_WL_DEMO_LOAN
    // preserving total policy_month_count=150 and sample_size=126.
    let mut plb_shift = plb_raw.clone();
    let iswl_idx = plb_shift["contract_value_verification"]["block_scopes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|s| s["block_id"] == "ISWL_NP_LOAN")
        .unwrap();
    let par_idx = plb_shift["contract_value_verification"]["block_scopes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|s| s["block_id"] == "PAR_WL_DEMO_LOAN")
        .unwrap();
    let iswl_pm =
        plb_shift["contract_value_verification"]["block_scopes"][iswl_idx]["policy_month_count"]
            .as_u64()
            .unwrap();
    let par_pm =
        plb_shift["contract_value_verification"]["block_scopes"][par_idx]["policy_month_count"]
            .as_u64()
            .unwrap();
    let iswl_obs = plb_shift["contract_value_verification"]["block_scopes"][iswl_idx]
        ["account_observations_checked"]
        .as_u64()
        .unwrap();
    let par_obs = plb_shift["contract_value_verification"]["block_scopes"][par_idx]
        ["account_observations_checked"]
        .as_u64()
        .unwrap();
    plb_shift["contract_value_verification"]["block_scopes"][iswl_idx]["policy_month_count"] =
        serde_json::json!(iswl_pm - 1);
    plb_shift["contract_value_verification"]["block_scopes"][iswl_idx]["account_observations_checked"] =
        serde_json::json!(iswl_obs - 2);
    plb_shift["contract_value_verification"]["block_scopes"][par_idx]["policy_month_count"] =
        serde_json::json!(par_pm + 1);
    plb_shift["contract_value_verification"]["block_scopes"][par_idx]["account_observations_checked"] =
        serde_json::json!(par_obs + 2);
    let tp_shift = write_file(&tmp, "plb_shift_blk.json", &plb_shift.to_string());
    let (c, v, _) = verify_manifest(&tp_shift, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for shifted block policy-month counts: {v}"
    );
    assert_eq!(v["ok"], false);

    // Stage 4 Round 16: contradictory scenario identities across POP/AV hierarchy.
    // (a) POP blocks[0] + AV block_scopes[0] scenario 0 -> 9 while scenarios & block_months stay 0.
    let mut plb_scen_ba = plb_raw.clone();
    plb_scen_ba["population_verification"]["blocks"][0]["scope_id"] =
        serde_json::json!("9:ISWL_NP_LOAN");
    plb_scen_ba["contract_value_verification"]["block_scopes"][0]["scenario_id"] =
        serde_json::json!(9);
    let tp_ba = write_file(&tmp, "plb_scen_ba.json", &plb_scen_ba.to_string());
    let (c, v, _) = verify_manifest(&tp_ba, &run_id);
    assert_eq!(c, Some(1), "expected rejection for POP/AV scenario 9: {v}");
    assert_eq!(v["ok"], false);

    // (b) POP scenarios[0] changed 0 -> 9.
    let mut plb_scen_only = plb_raw.clone();
    plb_scen_only["population_verification"]["scenarios"][0]["scope_id"] = serde_json::json!("9");
    let tp_so = write_file(&tmp, "plb_scen_only.json", &plb_scen_only.to_string());
    let (c, v, _) = verify_manifest(&tp_so, &run_id);
    assert_eq!(c, Some(1), "expected rejection for POP scenario 9: {v}");
    assert_eq!(v["ok"], false);

    // (c) POP block_months[0] leading "0:" replaced with "9:".
    let mut plb_bm_scen = plb_raw.clone();
    let orig_bm = plb_bm_scen["population_verification"]["block_months"][0]["scope_id"]
        .as_str()
        .unwrap()
        .to_string();
    let rest_bm = orig_bm.strip_prefix("0:").expect("expected 0: prefix");
    plb_bm_scen["population_verification"]["block_months"][0]["scope_id"] =
        serde_json::json!(format!("9:{rest_bm}"));
    let tp_bm = write_file(&tmp, "plb_bm_scen.json", &plb_bm_scen.to_string());
    let (c, v, _) = verify_manifest(&tp_bm, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for block_months scenario 9: {v}"
    );
    assert_eq!(v["ok"], false);

    // Stage 4 Round 17: (a) inception month 0 in POP block_months rejected.
    let mut plb_bm_m0 = plb_raw.clone();
    let first_bm_id = plb_bm_m0["population_verification"]["block_months"][0]["scope_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (prefix_m0, _) = first_bm_id.rsplit_once(':').unwrap();
    plb_bm_m0["population_verification"]["block_months"][0]["scope_id"] =
        serde_json::json!(format!("{prefix_m0}:0"));
    let tp_m0 = write_file(&tmp, "plb_bm_m0.json", &plb_bm_m0.to_string());
    let (c, v, _) = verify_manifest(&tp_m0, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for inception month 0 in block_months: {v}"
    );
    assert_eq!(v["ok"], false);

    // (b) Impossible monthly population counts (2,2 -> 3,1 on 2-policy ISWL block) rejected.
    let mut plb_bm_over = plb_raw.clone();
    let iswl_bm_indices: Vec<usize> = plb_bm_over["population_verification"]["block_months"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            s["scope_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("0:ISWL_NP_LOAN:"))
                .then_some(i)
        })
        .collect();
    assert!(iswl_bm_indices.len() >= 2, "expected >= 2 ISWL months");
    plb_bm_over["population_verification"]["block_months"][iswl_bm_indices[0]]["policy_month_count"] =
        serde_json::json!(3);
    plb_bm_over["population_verification"]["block_months"][iswl_bm_indices[1]]["policy_month_count"] =
        serde_json::json!(1);
    let tp_over = write_file(&tmp, "plb_bm_over.json", &plb_bm_over.to_string());
    let (c, v, _) = verify_manifest(&tp_over, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for impossible monthly counts (3,1): {v}"
    );
    assert_eq!(v["ok"], false);

    // Stage 4 Round 18: missing asset block_scopes (71/72 and 0/72) and out-of-horizon month 25.
    let mut plb_ast_drop1 = plb_raw.clone();
    plb_ast_drop1["asset_verification"]["block_scopes"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    let tp_ad1 = write_file(&tmp, "plb_ast_drop1.json", &plb_ast_drop1.to_string());
    let (c, v, _) = verify_manifest(&tp_ad1, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for 71/72 asset block_scopes: {v}"
    );
    assert_eq!(v["ok"], false);

    let mut plb_ast_clear = plb_raw.clone();
    plb_ast_clear["asset_verification"]["block_scopes"] = serde_json::json!([]);
    let tp_ac = write_file(&tmp, "plb_ast_clear.json", &plb_ast_clear.to_string());
    let (c, v, _) = verify_manifest(&tp_ac, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for 0/72 asset block_scopes: {v}"
    );
    assert_eq!(v["ok"], false);

    let mut plb_ast_m25 = plb_raw.clone();
    plb_ast_m25["asset_verification"]["block_scopes"][0]["month"] = serde_json::json!(25);
    let tp_m25 = write_file(&tmp, "plb_ast_m25.json", &plb_ast_m25.to_string());
    let (c, v, _) = verify_manifest(&tp_m25, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for out-of-horizon asset month 25: {v}"
    );
    assert_eq!(v["ok"], false);

    // Stage 4 Round 19: out-of-horizon reserve month 25, contradictory basis "gaap", and empty basis "".
    let mut plb_rsv_m25 = plb_raw.clone();
    plb_rsv_m25["reserve_coverage_verification"]["basis_scopes"][0]["month"] =
        serde_json::json!(25);
    let tp_rm25 = write_file(&tmp, "plb_rsv_m25.json", &plb_rsv_m25.to_string());
    let (c, v, _) = verify_manifest(&tp_rm25, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for out-of-horizon reserve month 25: {v}"
    );
    assert_eq!(v["ok"], false);

    let first_iswl_stat = plb_raw["reserve_coverage_verification"]["basis_scopes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|s| s["block_id"] == "ISWL_NP_LOAN" && s["basis"] == "statutory")
        .expect("ISWL statutory reserve scope");
    let mut plb_rsv_gaap = plb_raw.clone();
    plb_rsv_gaap["reserve_coverage_verification"]["basis_scopes"][first_iswl_stat]["basis"] =
        serde_json::json!("gaap");
    let tp_rg = write_file(&tmp, "plb_rsv_gaap.json", &plb_rsv_gaap.to_string());
    let (c, v, _) = verify_manifest(&tp_rg, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for contradictory reserve basis gaap: {v}"
    );
    assert_eq!(v["ok"], false);

    let mut plb_rsv_empty = plb_raw.clone();
    plb_rsv_empty["reserve_coverage_verification"]["basis_scopes"][first_iswl_stat]["basis"] =
        serde_json::json!("");
    let tp_re = write_file(&tmp, "plb_rsv_empty.json", &plb_rsv_empty.to_string());
    let (c, v, _) = verify_manifest(&tp_re, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for empty reserve basis: {v}"
    );
    assert_eq!(v["ok"], false);

    let mut plb_rsv_be = plb_raw;
    plb_rsv_be["reserve_coverage_verification"]["basis_scopes"][first_iswl_stat]["basis"] =
        serde_json::json!("best_estimate");
    let tp_rbe = write_file(&tmp, "plb_rsv_be.json", &plb_rsv_be.to_string());
    let (c, v, _) = verify_manifest(&tp_rbe, &run_id);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for statutory->best_estimate relabel: {v}"
    );
    assert_eq!(v["ok"], false);

    // 2. PAR_WL_DEMO_LOAN-only (loans > AV) and 3. WL_20PAY_LOAN-only (loan-only, no AV).
    let base_csv = std::fs::read_to_string(data.join("inforce/policy_loans_policies.csv")).unwrap();
    let mut lines = base_csv.lines();
    let header = lines.next().unwrap();
    let rows: Vec<&str> = lines.collect();
    let base_cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&plb_cfg_path).unwrap()).unwrap();
    let holdings_abs = data
        .join("inforce/nport_sample_holdings.csv")
        .to_str()
        .unwrap()
        .to_string();
    let mappings_abs = common::synthetic_run_root()
        .join("config/product_mappings.toml")
        .to_str()
        .unwrap()
        .to_string();

    for (label, ids) in [
        ("par_wl_loan_only", vec!["9601", "9602"]),
        ("wl_loan_only", vec!["9401", "9402", "9403"]),
    ] {
        let mut filtered = format!("{header}\n");
        for r in &rows {
            if ids.iter().any(|id| r.starts_with(&format!("{id},"))) {
                filtered.push_str(r);
                filtered.push('\n');
            }
        }
        let csv_p = write_file(&tmp, &format!("{label}.csv"), &filtered);
        let mut cfg = base_cfg.clone();
        cfg["run_name"] = serde_json::json!(label);
        cfg["contract_file"] = serde_json::json!(csv_p.to_str().unwrap());
        cfg["holdings_file"] = serde_json::json!(holdings_abs);
        cfg["product_mappings"] = serde_json::json!(mappings_abs);
        let cfg_p = write_file(&tmp, &format!("{label}.json"), &cfg.to_string());
        let out_dir = tempfile::tempdir().unwrap();
        let (code, stdout, stderr) = run_cmd(&[
            "run",
            "--config",
            cfg_p.to_str().unwrap(),
            "--data-dir",
            data_s,
            "--output-dir",
            out_dir.path().to_str().unwrap(),
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert_eq!(code, Some(0), "{label} failed: {stderr}");
        let run_id = completed_run_id(&stdout);
        let manifest_path = out_dir.path().join("runs").join(format!("{run_id}.json"));
        let (c, v, err) = verify_manifest(&manifest_path, &run_id);
        assert_eq!(c, Some(0), "{label} rejected: {v} {err}");
        assert_eq!(v["ok"], true);
        assert_eq!(v["publication_status"], "eligible");
    }

    // 4. Stage 4 Round 12: partially applicable (9401 WL + 9601 PAR_WL over 3 months).
    let mut partial_csv = format!("{header}\n");
    for r in &rows {
        if r.starts_with("9401,") || r.starts_with("9601,") {
            partial_csv.push_str(r);
            partial_csv.push('\n');
        }
    }
    let partial_csv_p = write_file(&tmp, "partial_9401_9601.csv", &partial_csv);
    let mut pcfg = base_cfg;
    pcfg["run_name"] = serde_json::json!("partial_9401_9601");
    pcfg["contract_file"] = serde_json::json!(partial_csv_p.to_str().unwrap());
    pcfg["holdings_file"] = serde_json::json!(holdings_abs);
    pcfg["product_mappings"] = serde_json::json!(mappings_abs);
    pcfg["projection_months"] = serde_json::json!(3);
    let pcfg_p = write_file(&tmp, "partial_9401_9601.json", &pcfg.to_string());
    let out_partial = tempfile::tempdir().unwrap();
    let (code, stdout, stderr) = run_cmd(&[
        "run",
        "--config",
        pcfg_p.to_str().unwrap(),
        "--data-dir",
        data_s,
        "--output-dir",
        out_partial.path().to_str().unwrap(),
        "--dry-run",
        "--write-monthly-json",
    ]);
    assert_eq!(code, Some(0), "partial_9401_9601 failed: {stderr}");
    let partial_rid = completed_run_id(&stdout);
    let partial_mp = out_partial
        .path()
        .join("runs")
        .join(format!("{partial_rid}.json"));
    let (c, v, err) = verify_manifest(&partial_mp, &partial_rid);
    assert_eq!(c, Some(0), "partial_9401_9601 rejected: {v} {err}");
    assert_eq!(v["ok"], true);
    assert_eq!(v["publication_status"], "eligible");

    let mut partial_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&partial_mp).unwrap()).unwrap();
    partial_json["contract_value_verification"]["cohort_bias"]["sample_size"] =
        serde_json::json!(2);
    partial_json["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(2);
    let partial_tampered = write_file(&tmp, "partial_tampered.json", &partial_json.to_string());
    let (c, v, _) = verify_manifest(&partial_tampered, &partial_rid);
    assert_eq!(c, Some(1));
    assert_eq!(v["ok"], false);

    // 5. Zero-balance ISWL (policy 9206, fund_value=0, 1 month): exact account_observations_checked=2.
    let iswl_cfg_path = data.join("configs/iswl_block.json");
    let iswl_cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&iswl_cfg_path).unwrap()).unwrap();
    let iswl_csv_name = iswl_cfg["contract_file"].as_str().unwrap();
    let iswl_csv_raw = std::fs::read_to_string(data.join(iswl_csv_name)).unwrap();
    let mut iswl_lines = iswl_csv_raw.lines();
    let iswl_header = iswl_lines.next().unwrap();
    let row_9206 = iswl_lines
        .find(|l| l.starts_with("9206,"))
        .expect("policy 9206 in iswl_policies.csv");
    let mut cols_9206: Vec<&str> = row_9206.split(',').collect();
    let fund_idx = iswl_header
        .split(',')
        .position(|h| h == "fund_value")
        .expect("fund_value column in iswl_policies.csv");
    cols_9206[fund_idx] = "0";
    let iswl_zero_csv = format!("{iswl_header}\n{}\n", cols_9206.join(","));
    let iswl_zero_csv_p = write_file(&tmp, "iswl_9206_zero.csv", &iswl_zero_csv);
    let mut izcfg = iswl_cfg;
    izcfg["run_name"] = serde_json::json!("iswl_9206_zero");
    izcfg["contract_file"] = serde_json::json!(iswl_zero_csv_p.to_str().unwrap());
    izcfg["holdings_file"] = serde_json::json!(holdings_abs);
    izcfg["product_mappings"] = serde_json::json!(mappings_abs);
    izcfg["projection_months"] = serde_json::json!(1);
    let izcfg_p = write_file(&tmp, "iswl_9206_zero.json", &izcfg.to_string());
    let out_iz = tempfile::tempdir().unwrap();
    let (code, stdout, stderr) = run_cmd(&[
        "run",
        "--config",
        izcfg_p.to_str().unwrap(),
        "--data-dir",
        data_s,
        "--output-dir",
        out_iz.path().to_str().unwrap(),
        "--dry-run",
        "--write-monthly-json",
    ]);
    assert_eq!(code, Some(0), "iswl_9206_zero failed: {stderr}");
    let iz_rid = completed_run_id(&stdout);
    let iz_mp = out_iz.path().join("runs").join(format!("{iz_rid}.json"));
    let (c, v, err) = verify_manifest(&iz_mp, &iz_rid);
    assert_eq!(c, Some(0), "iswl_9206_zero rejected: {v} {err}");
    assert_eq!(v["ok"], true);
    assert_eq!(v["publication_status"], "eligible");

    let iz_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&iz_mp).unwrap()).unwrap();
    assert_eq!(
        iz_json["contract_value_verification"]["block_scopes"][0]["account_observations_checked"],
        serde_json::json!(2)
    );
    assert_eq!(
        iz_json["contract_value_verification"]["cohort_bias"]["sample_size"],
        serde_json::json!(2)
    );

    let mut iz_drop = iz_json.clone();
    iz_drop["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(1);
    iz_drop["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(1);
    let iz_drop_p = write_file(&tmp, "iswl_9206_drop.json", &iz_drop.to_string());
    let (c, v, _) = verify_manifest(&iz_drop_p, &iz_rid);
    assert_eq!(c, Some(1), "expected rejection for sample_size=1: {v}");
    assert_eq!(v["ok"], false);

    let mut iz_missing = iz_json;
    iz_missing["contract_value_verification"]["block_scopes"][0]
        .as_object_mut()
        .unwrap()
        .remove("account_observations_checked");
    let iz_missing_p = write_file(&tmp, "iswl_9206_missing.json", &iz_missing.to_string());
    let (c, v, _) = verify_manifest(&iz_missing_p, &iz_rid);
    assert_eq!(
        c,
        Some(1),
        "expected rejection for missing account_observations_checked: {v}"
    );
    assert_eq!(v["ok"], false);
}
