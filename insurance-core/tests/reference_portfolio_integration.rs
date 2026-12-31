use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use actuarial_math::common::numerical::NumericalPolicy;
use actuarial_math::common::reference_portfolio::{
    ObservedCaseOutput, ReferenceCalculationClass, ReferenceCase, evaluate_reference_portfolio,
    load_and_validate_portfolio,
};
use insurance_core::reference_runner::{
    ExecutionMode, execute_reference_portfolio, verify_reference_portfolio_dir,
};
use rayon::prelude::*;
use tempfile::TempDir;

fn portfolio_dir(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../data/reference/portfolio")
        .join(version)
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("create temp subdir");
    for entry in std::fs::read_dir(src).expect("read source dir") {
        let entry = entry.expect("dir entry");
        let ty = entry.file_type().expect("file type");
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy fixture file");
        }
    }
}

#[test]
fn reviewer_can_reconstruct_reserve_and_bond_cases_purely_from_toml() {
    let v1 = portfolio_dir("v1");

    // 1. Term prospective reserve reconstruction purely from TOML inputs
    let term_raw =
        std::fs::read_to_string(v1.join("term_prospective_reserve/ord_20y_level_term.toml"))
            .expect("read term TOML");
    let term_case: ReferenceCase = toml::from_str(&term_raw).expect("parse term ReferenceCase");
    let q: Vec<f64> = term_case.inputs["mortality_rates"]
        .as_array()
        .expect("mortality_rates array")
        .iter()
        .map(|v| v.as_f64().expect("f64 rate"))
        .collect();
    let face = term_case.inputs["face_amount"]
        .as_f64()
        .expect("face_amount");
    let v = 1.0 / (1.0 + term_case.inputs["interest"].as_f64().expect("interest"));
    let n = q.len();
    let mut a = vec![0.0; n + 1];
    let mut ann = vec![0.0; n + 1];
    for t in (0..n).rev() {
        let p = 1.0 - q[t];
        a[t] = v * (q[t] + p * a[t + 1]);
        ann[t] = 1.0 + v * p * ann[t + 1];
    }
    let nlp = a[0] / ann[0];
    let expected_map: BTreeMap<String, f64> = term_case
        .expected_intermediates
        .iter()
        .chain(&term_case.expected_finals)
        .map(|cp| (cp.id.clone(), cp.expected))
        .collect();
    assert!((face * nlp - expected_map["net_level_premium_annual"]).abs() < 1e-12);
    assert!((face * (a[5] - nlp * ann[5]) - expected_map["terminal_reserve_y5"]).abs() < 1e-12);
    assert!((face * (a[10] - nlp * ann[10]) - expected_map["terminal_reserve_y10"]).abs() < 1e-12);
    assert!((face * (a[15] - nlp * ann[15]) - expected_map["terminal_reserve_y15"]).abs() < 1e-12);
    assert!((face * (a[20] - nlp * ann[20]) - expected_map["terminal_reserve_y20"]).abs() < 1e-12);

    // 2. Bond asset DCF reconstruction purely from TOML inputs
    let bond_raw = std::fs::read_to_string(
        v1.join("discounted_bond_cash_flows/ord_semiannual_coupon_bond.toml"),
    )
    .expect("read bond TOML");
    let bond_case: ReferenceCase = toml::from_str(&bond_raw).expect("parse bond ReferenceCase");
    let par = bond_case.inputs["par_value"].as_f64().expect("par_value");
    let cpn = par
        * bond_case.inputs["coupon_rate"]
            .as_f64()
            .expect("coupon_rate")
        / 2.0;
    let r = bond_case.inputs["annual_yield"]
        .as_f64()
        .expect("annual_yield");
    let pv_m6 = cpn * (1.0 + r).powf(-6.0 / 12.0);
    let pv_m12 = cpn * (1.0 + r).powf(-12.0 / 12.0);
    let pv_m18 = cpn * (1.0 + r).powf(-18.0 / 12.0);
    let pv_m24 = (cpn + par) * (1.0 + r).powf(-24.0 / 12.0);
    let total = pv_m6 + pv_m12 + pv_m18 + pv_m24;
    let bond_exp: BTreeMap<String, f64> = bond_case
        .expected_intermediates
        .iter()
        .chain(&bond_case.expected_finals)
        .map(|cp| (cp.id.clone(), cp.expected))
        .collect();
    assert!((pv_m6 - bond_exp["pv_m6"]).abs() < 1e-12);
    assert!((pv_m12 - bond_exp["pv_m12"]).abs() < 1e-12);
    assert!((pv_m18 - bond_exp["pv_m18"]).abs() < 1e-12);
    assert!((pv_m24 - bond_exp["pv_m24"]).abs() < 1e-12);
    assert!((total - bond_exp["total_market_value"]).abs() < 1e-12);
}

#[test]
fn v1_portfolio_passes_all_nine_classes_and_publishes_coverage_gaps() {
    let v1 = portfolio_dir("v1");
    let policy = NumericalPolicy::default_policy();
    let seq = verify_reference_portfolio_dir(&v1, None, &policy, ExecutionMode::Sequential)
        .expect("sequential v1 run succeeds");
    let par = verify_reference_portfolio_dir(&v1, None, &policy, ExecutionMode::Parallel)
        .expect("parallel v1 run succeeds");

    assert!(seq.all_passed(), "v1 report failed: {seq:#?}");
    assert_eq!(seq.cases_total, 27);
    assert_eq!(seq.cases_evaluated, 27);
    assert_eq!(seq.cases_passed, 27);
    assert_eq!(seq.cases_failed, 0);
    for class in ReferenceCalculationClass::ALL {
        assert!(
            seq.coverage_matrix.counts_by_class[&class] >= 1,
            "missing coverage for {class:?}"
        );
    }
    assert_eq!(seq.coverage_matrix.total_cells, 27);
    assert_eq!(seq.coverage_matrix.covered_cells, 27);
    assert_eq!(seq.coverage_matrix.coverage_gaps.len(), 0);
    assert_eq!(seq.case_results, par.case_results);
}

#[test]
fn shifted_discount_period_fails_ref02_even_when_sequential_and_parallel_agree() {
    let v1 = portfolio_dir("v1");
    let policy = NumericalPolicy::default_policy();
    let (manifest, cases, manifest_hash) = load_and_validate_portfolio(&v1).expect("load v1");
    let mut observed =
        execute_reference_portfolio(&cases, ExecutionMode::Sequential).expect("execute v1");

    let bond_case = cases
        .iter()
        .find(|c| c.case_id == "ref_bond_ord_001")
        .expect("bond case");
    let par = bond_case.inputs["par_value"].as_f64().expect("par");
    let cpn = par * bond_case.inputs["coupon_rate"].as_f64().expect("coupon") / 2.0;
    let r = bond_case.inputs["annual_yield"].as_f64().expect("yield");
    let flows = [(6u32, cpn), (12, cpn), (18, cpn), (24, cpn + par)];

    // Deliberate 1-period early discounting bug shared identically across sequential and Rayon paths.
    let shifted_pvs_seq: Vec<(u32, f64)> = flows
        .iter()
        .map(|&(m, cf)| (m, cf * (1.0 + r).powf(-((m - 6) as f64 / 12.0))))
        .collect();
    let shifted_total_seq: f64 = shifted_pvs_seq.iter().map(|(_, pv)| *pv).sum();
    let shifted_total_par: f64 = flows
        .par_iter()
        .map(|&(m, cf)| cf * (1.0 + r).powf(-((m - 6) as f64 / 12.0)))
        .sum();
    assert_eq!(shifted_total_seq.to_bits(), shifted_total_par.to_bits());

    let bond_obs: &mut ObservedCaseOutput = observed
        .iter_mut()
        .find(|o| o.case_id == "ref_bond_ord_001")
        .expect("bond observed");
    for (m, pv) in shifted_pvs_seq {
        bond_obs.intermediates.insert(format!("pv_m{m}"), pv);
    }
    bond_obs
        .finals
        .insert("total_market_value".to_string(), shifted_total_seq);

    let report =
        evaluate_reference_portfolio(&manifest, &manifest_hash, &cases, &observed, &policy, None)
            .expect("evaluate");
    assert!(!report.ref02_passed);
    assert!(!report.all_passed());
    assert_eq!(report.cases_failed, 1);
    let failed = report
        .case_results
        .iter()
        .find(|r| r.case_id == "ref_bond_ord_001")
        .expect("bond result");
    assert!(!failed.passed);
    assert!(
        failed
            .checkpoints
            .iter()
            .any(|cp| cp.checkpoint_id == "total_market_value" && !cp.passed)
    );
}

#[test]
fn v1_to_v2_revision_sample_passes_and_undeclared_change_fails() {
    let v1 = portfolio_dir("v1");
    let v2 = portfolio_dir("v2_revision_sample");
    let policy = NumericalPolicy::default_policy();

    let passed = verify_reference_portfolio_dir(&v2, Some(&v1), &policy, ExecutionMode::Sequential)
        .expect("v2 revision verifies cleanly");
    assert!(passed.all_passed(), "v2 failed: {passed:#?}");
    assert_eq!(passed.revision_verified, Some(true));
    assert_eq!(passed.cases_passed, 2);

    let tmp = TempDir::new().expect("tempdir");
    copy_dir_all(&v2, tmp.path());
    let man_path = tmp.path().join("manifest.toml");
    let man_text = std::fs::read_to_string(&man_path).expect("read v2 manifest");
    let mut doc: toml::Value = toml::from_str(&man_text).expect("parse v2 manifest");
    let changed = doc["revision"]["changed_cases"]
        .as_array_mut()
        .expect("changed_cases array");
    changed.pop();
    std::fs::write(&man_path, toml::to_string(&doc).expect("serialize"))
        .expect("write stripped manifest");

    let failed =
        verify_reference_portfolio_dir(tmp.path(), Some(&v1), &policy, ExecutionMode::Sequential)
            .expect("returns structured revision failure");
    assert!(!failed.ref01_passed);
    assert!(!failed.all_passed());
    assert_eq!(failed.revision_verified, Some(false));
    assert!(
        failed
            .integrity_errors
            .iter()
            .any(|e| e.contains("unexplained revision change"))
    );
}

#[test]
fn tampered_v1_case_file_fails_sha256_integrity_check() {
    let tmp = TempDir::new().expect("tempdir");
    copy_dir_all(&portfolio_dir("v1"), tmp.path());
    let bond_path = tmp
        .path()
        .join("discounted_bond_cash_flows/ord_semiannual_coupon_bond.toml");
    let updated = std::fs::read_to_string(&bond_path)
        .expect("read bond fixture")
        .replace("Total bond market value", "Tampered market value");
    std::fs::write(&bond_path, updated).expect("write tampered fixture");

    let err = verify_reference_portfolio_dir(
        tmp.path(),
        None,
        &NumericalPolicy::default_policy(),
        ExecutionMode::Sequential,
    )
    .expect_err("tampered SHA-256 must fail");
    assert!(
        err.iter().any(|e| e.contains("SHA-256 mismatch")),
        "{err:?}"
    );
}
