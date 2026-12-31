//! Portable external run-root pilot integration tests (Plan 1 / PR 1).
//!
//! Exercises `rips-engine` strictly from an unrelated empty working directory
//! against self-contained temporary external run roots (`<root>/data/` +
//! `<root>/config/product_mappings.toml`) using synthetic closed-form tables.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn engine_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rips-engine"))
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// Write a tiny closed-form issue-age × policy-year CSV table (ages 20..=70, through attained age 120).
fn write_synthetic_age_dur_csv(path: &Path, f: impl Fn(u32, u32) -> f64) {
    let mut csv = String::from("Issue_Age,Policy_Year,Rate\n");
    for age in 20..=70 {
        let max_year = 121 - age;
        for year in 1..=max_year {
            csv.push_str(&format!("{age},{year},{:.6}\n", f(age, year)));
        }
    }
    write_file(path, &csv);
}

/// Write a tiny closed-form attained-age CSV table (ages 0..=120).
fn write_synthetic_age_csv(path: &Path, f: impl Fn(u32) -> f64) {
    let mut csv = String::from("Attained_Age,Rate\n");
    for age in 0..=120 {
        csv.push_str(&format!("{age},{:.6}\n", f(age)));
    }
    write_file(path, &csv);
}

/// Populate a portable external run root containing synthetic Fixed + UL + ALM inputs.
fn build_portable_root(root: &Path) -> PathBuf {
    let data = root.join("data");
    let config_dir = root.join("config");
    fs::create_dir_all(&config_dir).unwrap();

    // Reuse starter canonical mappings, retargeting TERM_20 onto this pilot's synthetic bundles.
    let mappings = fs::read_to_string(repo_root().join("starter/config/product_mappings.toml"))
        .unwrap()
        .replace(
            "assumption_set = \"starter_fixed_statutory\"",
            "assumption_set = \"fixed_statutory_1980cso_4pct\"",
        )
        .replace(
            "assumption_set = \"starter_ul_best_estimate\"",
            "assumption_set = \"ul_smoke_be\"",
        );
    write_file(&config_dir.join("product_mappings.toml"), &mappings);
    fs::create_dir_all(data.join("valuation-methods")).unwrap();
    fs::copy(
        repo_root().join("data/valuation-methods/library.toml"),
        data.join("valuation-methods/library.toml"),
    )
    .unwrap();

    // Synthetic closed-form mortality table matching the bundle name expected by TERM_20.
    let mort_rate = |age: u32, year: u32| -> f64 {
        let attained = age + year - 1;
        if attained >= 120 {
            1.0
        } else {
            let x = attained as f64;
            (0.0005 + 0.00003 * x * x / 10.0).min(1.0)
        }
    };
    write_synthetic_age_dur_csv(
        &data.join("tables/mortality/synth_mort/male.csv"),
        mort_rate,
    );
    write_file(
        &data.join("tables/mortality/synth_mort/set.toml"),
        r#"
name = "1980_cso_male_alb"
categorical = ["Gender"]

[[table]]
file = "male.csv"
Gender = ["M", "F"]
"#,
    );

    // Synthetic lapse table.
    write_synthetic_age_dur_csv(&data.join("tables/lapse/lapse_simple.csv"), |_age, year| {
        if year <= 10 {
            (11 - year) as f64 * 10.0
        } else {
            20.0
        }
    });

    // Synthetic COI table (single M/F x NS/PF/SPF/PSM/SM set).
    let coi_rate = |age: u32, year: u32| -> f64 {
        let x = (age + year - 1) as f64;
        (0.60 + 0.002 * x * x / 10.0).min(500.0)
    };
    for fname in [
        "m_spf.csv",
        "m_pf.csv",
        "m_ns.csv",
        "m_psm.csv",
        "m_sm.csv",
        "f_spf.csv",
        "f_pf.csv",
        "f_ns.csv",
        "f_psm.csv",
        "f_sm.csv",
    ] {
        write_synthetic_age_dur_csv(&data.join("tables/coi").join(fname), coi_rate);
    }
    write_file(
        &data.join("tables/coi/set.toml"),
        r#"
name = "coi"
categorical = ["Gender", "Risk_Class"]

[[table]]
file = "m_spf.csv"
Gender = "M"
Risk_Class = "SPF"
[[table]]
file = "m_pf.csv"
Gender = "M"
Risk_Class = "PF"
[[table]]
file = "m_ns.csv"
Gender = "M"
Risk_Class = "NS"
[[table]]
file = "m_psm.csv"
Gender = "M"
Risk_Class = "PSM"
[[table]]
file = "m_sm.csv"
Gender = "M"
Risk_Class = "SM"
[[table]]
file = "f_spf.csv"
Gender = "F"
Risk_Class = "SPF"
[[table]]
file = "f_pf.csv"
Gender = "F"
Risk_Class = "PF"
[[table]]
file = "f_ns.csv"
Gender = "F"
Risk_Class = "NS"
[[table]]
file = "f_psm.csv"
Gender = "F"
Risk_Class = "PSM"
[[table]]
file = "f_sm.csv"
Gender = "F"
Risk_Class = "SM"
"#,
    );

    // Synthetic unit load + corridor tables.
    write_synthetic_age_dur_csv(&data.join("tables/expense/unit_load.csv"), |_a, _y| 1.2);
    write_synthetic_age_csv(&data.join("tables/corridor/corridor_factors.csv"), |age| {
        if age <= 40 {
            2.5
        } else if age <= 75 {
            (2.5 - (age - 40) as f64 * 0.04).max(1.05)
        } else {
            1.05
        }
    });

    // Synthetic assumption bundles (both TERM_20 statutory and UL best-estimate).
    write_file(
        &data.join("assumptions/use-cases/fixed_statutory_1980cso_4pct.toml"),
        r#"
bundle_id       = "fixed_statutory_1980cso_4pct"
effective_start = "2025-01-01"
description     = "Synthetic fixed statutory basis for portable-root pilot."

[discount]
rate = 0.04

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "1980_cso_male_alb"
"#,
    );
    write_file(
        &data.join("assumptions/use-cases/ul_smoke_be.toml"),
        r#"
bundle_id       = "ul_smoke_be"
effective_start = "2025-01-01"
description     = "Synthetic UL best-estimate basis for portable-root pilot."

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "1980_cso_male_alb"

[behavior.lapse.base]
table = "lapse_simple"
"#,
    );

    // Minimal synthetic UL product mapped to UL_BASIC.
    write_file(
        &data.join("products/ul_smoke.toml"),
        r#"
corridor_factors_table = "corridor_factors"

[product]
product_id = "UL_Smoke"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.03

[constraints]
issue_age = [18, 70]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12

[[charges]]
name = "policy_fee"
amount = 60.0
frequency = "Annual"
basis = "Flat"

[[charges]]
name = "premium_load"
amount = 0.05
frequency = "PerPremium"
basis = "PercentOfPremium"

[[charges]]
name = "unit_load"
amount = 0.25
frequency = "Monthly"
basis = "PerThousand"

[surrender_schedule]
is_percentage = true
charges = [0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]

[[rate_table_mappings]]
role = "coi"
table = "coi"

[[rate_table_mappings]]
role = "unit_load"
table = "unit_load"

[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "ul_smoke_be"
"#,
    );

    // Minimal synthetic Fixed + UL inforce (3 policies).
    write_file(
        &data.join("inforce/smoke_policies.csv"),
        "\
policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date
1001,TERM_20,35,M,NS,250000,450,Annual,2026-01-01
1002,TERM_20,42,F,PF,150000,320,Monthly,2025-06-01
2001,ul_smoke,40,M,NS,200000,3000,Monthly,2026-01-01
",
    );

    // Minimal synthetic bond portfolio holdings (ALM).
    write_file(
        &data.join("inforce/smoke_holdings.csv"),
        "\
cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,book_yield,oas,effective_duration,spread_duration,swap_direction,swap_floating_spread,swap_reset_months
912828001,Synthetic Treasury Note 4.00% 2036,USGovt,1,500000,0.040,2036-01-01,500000,500000,0,0.040,,8.0,
912828002,Synthetic Treasury Note 4.50% 2041,USGovt,1,500000,0.045,2041-01-01,500000,500000,0,0.045,,11.0,
",
    );

    // Run config using relative paths (resolved against --data-dir / RIPS_DATA_DIR).
    write_file(
        &root.join("run.json"),
        r#"{
  "run_name": "portable_smoke",
  "projection_date": "2026-01-01",
  "contract_file": "inforce/smoke_policies.csv",
  "projection_months": 12,
  "asset_model": "bond_portfolio",
  "parallel": false,
  "premium_factor": 0.01,
  "holdings_file": "inforce/smoke_holdings.csv",
  "outer_loop_assumption_bundle": "ul_smoke_be"
}"#,
    );

    data
}

fn load_single_manifest(output_dir: &Path) -> Value {
    let runs_dir = output_dir.join("runs");
    let manifests: Vec<PathBuf> = fs::read_dir(&runs_dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", runs_dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|ext| ext == "json")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.ends_with("_monthly.json"))
        })
        .collect();
    assert_eq!(
        manifests.len(),
        1,
        "expected exactly 1 manifest JSON in {}, got {:?}",
        runs_dir.display(),
        manifests
    );
    let raw = fs::read_to_string(&manifests[0]).unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn load_single_replay_bundle(output_dir: &Path) -> Option<Value> {
    let runs_dir = output_dir.join("runs");
    let bundle_path = fs::read_dir(&runs_dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".replay"))
        })?
        .join("bundle.json");
    if !bundle_path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(bundle_path).ok()?;
    serde_json::from_str(&raw).ok()
}

#[test]
fn portable_run_root_invariance_and_env_precedence() {
    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    let out_a = tempfile::tempdir().unwrap();
    let out_b = tempfile::tempdir().unwrap();
    let unrelated_cwd = tempfile::tempdir().unwrap();

    let data_a = build_portable_root(root_a.path());
    let data_b = build_portable_root(root_b.path());

    // Run 1: omit --data-dir and select root_a strictly via RIPS_DATA_DIR.
    let status_a = Command::new(engine_bin())
        .current_dir(unrelated_cwd.path())
        .env("RIPS_DATA_DIR", &data_a)
        .args([
            "run",
            "--config",
            root_a.path().join("run.json").to_str().unwrap(),
            "--output-dir",
            out_a.path().to_str().unwrap(),
            "--dry-run",
            "--write-monthly-json",
        ])
        .output()
        .unwrap();
    assert!(
        status_a.status.success(),
        "run A failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&status_a.stdout),
        String::from_utf8_lossy(&status_a.stderr)
    );

    // Run 2: pass --data-dir pointing at root_b while RIPS_DATA_DIR is bogus.
    let status_b = Command::new(engine_bin())
        .current_dir(unrelated_cwd.path())
        .env("RIPS_DATA_DIR", "/nonexistent/rips-data-dir")
        .args([
            "run",
            "--config",
            root_b.path().join("run.json").to_str().unwrap(),
            "--data-dir",
            data_b.to_str().unwrap(),
            "--output-dir",
            out_b.path().to_str().unwrap(),
            "--dry-run",
            "--write-monthly-json",
        ])
        .output()
        .unwrap();
    assert!(
        status_b.status.success(),
        "run B failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&status_b.stdout),
        String::from_utf8_lossy(&status_b.stderr)
    );

    let man_a = load_single_manifest(out_a.path());
    let man_b = load_single_manifest(out_b.path());

    // Contract counts, input hashes, and mapping hash must match identically across roots.
    assert_eq!(man_a["total_policies"], 3);
    assert_eq!(man_a["successful_policies"], 3);
    assert_eq!(man_a["failed_policies"], 0);
    assert_eq!(man_a["total_policies"], man_b["total_policies"]);
    assert_eq!(man_a["successful_policies"], man_b["successful_policies"]);
    assert_eq!(man_a["failed_policies"], man_b["failed_policies"]);
    assert_eq!(man_a["total_transactions"], man_b["total_transactions"]);
    assert_eq!(man_a["blocks_processed"], man_b["blocks_processed"]);
    assert_eq!(
        man_a["account_mapping_hash"], man_b["account_mapping_hash"],
        "account_mapping_hash mismatch across roots"
    );
    assert!(
        man_a["account_mapping_hash"].as_str().is_some(),
        "expected account_mapping_hash to be recorded"
    );
    assert_eq!(man_a["product_hashes"], man_b["product_hashes"]);
    assert_eq!(man_a["assumption_hashes"], man_b["assumption_hashes"]);
    assert_eq!(man_a["rate_table_hashes"], man_b["rate_table_hashes"]);
    assert_eq!(
        man_a["lineage_fingerprints"], man_b["lineage_fingerprints"],
        "lineage_fingerprints mismatch across roots"
    );

    // Monthly block results emitted via --write-monthly-json must also match identically.
    let load_monthly = |output_dir: &Path| -> Value {
        let runs_dir = output_dir.join("runs");
        let path = fs::read_dir(&runs_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("_monthly.json"))
            })
            .unwrap_or_else(|| panic!("expected *_monthly.json in {}", runs_dir.display()));
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    };
    let monthly_a = load_monthly(out_a.path());
    let monthly_b = load_monthly(out_b.path());
    assert_eq!(
        monthly_a, monthly_b,
        "monthly projection results differ across external roots"
    );

    // If replay bundles were emitted, compare recorded artifact SHA-256 digests.
    if let (Some(ba), Some(bb)) = (
        load_single_replay_bundle(out_a.path()),
        load_single_replay_bundle(out_b.path()),
    ) {
        let digest_map = |b: &Value| -> std::collections::BTreeMap<String, String> {
            b["artifacts"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| {
                            Some((
                                a["logical_path"].as_str()?.to_string(),
                                a["sha256"].as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let da = digest_map(&ba);
        let db = digest_map(&bb);
        assert_eq!(da, db, "replay bundle artifact digests differ across roots");
    }
}

#[test]
fn portable_inspect_honors_rips_data_dir_without_cwd_fallback() {
    let root = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let unrelated_cwd = tempfile::tempdir().unwrap();
    let data = build_portable_root(root.path());

    let output = Command::new(engine_bin())
        .current_dir(unrelated_cwd.path())
        .env("RIPS_DATA_DIR", &data)
        .args(["inspect", "--output-dir", out.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "inspect failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let catalog: Value = serde_json::from_slice(&output.stdout).expect("valid inspect JSON");
    assert!(
        catalog["products"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()),
        "expected non-empty products from external root"
    );
    assert!(
        catalog["rate_tables"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()),
        "expected non-empty rate_tables from external root"
    );
    assert!(
        catalog["items"].is_object(),
        "expected item inventory from sibling config/product_mappings.toml"
    );
}

#[test]
fn missing_data_dir_and_missing_explicit_product_mappings_fail_loudly() {
    let root = tempfile::tempdir().unwrap();
    let out_a = tempfile::tempdir().unwrap();
    let out_b = tempfile::tempdir().unwrap();
    let data = build_portable_root(root.path());

    // Case A: Run from repo root (where ./data exists) with invalid RIPS_DATA_DIR.
    // Must fail loudly rather than falling back to ./data.
    let bad_env = Command::new(engine_bin())
        .current_dir(repo_root())
        .env("RIPS_DATA_DIR", "/nonexistent/path/rips-data")
        .args([
            "run",
            "--config",
            root.path().join("run.json").to_str().unwrap(),
            "--output-dir",
            out_a.path().to_str().unwrap(),
            "--dry-run",
            "--write-monthly-json",
        ])
        .output()
        .unwrap();
    assert!(
        !bad_env.status.success(),
        "expected failure for nonexistent RIPS_DATA_DIR, got success:\n{}",
        String::from_utf8_lossy(&bad_env.stdout)
    );

    // Case B: Explicitly set product_mappings to a missing file; must fail loudly
    // instead of silently falling back to sibling config/product_mappings.toml.
    let bad_cfg_path = root.path().join("run_bad_mappings.json");
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(root.path().join("run.json")).unwrap()).unwrap();
    cfg["product_mappings"] = Value::String("config/does_not_exist.toml".into());
    fs::write(&bad_cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let bad_pm = Command::new(engine_bin())
        .current_dir(repo_root())
        .env_remove("RIPS_DATA_DIR")
        .args([
            "run",
            "--config",
            bad_cfg_path.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--output-dir",
            out_b.path().to_str().unwrap(),
            "--dry-run",
            "--write-monthly-json",
        ])
        .output()
        .unwrap();
    assert!(
        !bad_pm.status.success(),
        "expected failure for missing explicit product_mappings, got success:\n{}",
        String::from_utf8_lossy(&bad_pm.stdout)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&bad_pm.stdout),
        String::from_utf8_lossy(&bad_pm.stderr)
    );
    assert!(
        combined.contains("product_mappings"),
        "expected error output to mention product_mappings, got:\n{combined}"
    );
}
