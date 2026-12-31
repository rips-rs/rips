//! Clean-room synthetic starter-kit smoke and integrity tests (Plan 1 / PR 2).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use actuarial_math::product::ProductMappingConfig;
use insurance_core::chart_of_accounts::ChartOfAccounts;
use serde_json::Value;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn starter_root() -> PathBuf {
    repo_root().join("starter")
}

fn engine_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rips-engine"))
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
        "expected 1 manifest JSON in {}, got {:?}",
        runs_dir.display(),
        manifests
    );
    serde_json::from_str(&fs::read_to_string(&manifests[0]).unwrap()).unwrap()
}

#[test]
fn starter_kit_generator_is_in_sync() {
    let output = Command::new("python3")
        .current_dir(repo_root())
        .args(["-B", "scripts/generate_starter_kit.py", "--check"])
        .output()
        .expect("run generate_starter_kit.py --check");
    assert!(
        output.status.success(),
        "starter-kit generator drift detected:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn starter_kit_mappings_are_total_and_chart_valid() {
    let pm_path = starter_root().join("config/product_mappings.toml");
    let cfg = ProductMappingConfig::load_from_file(&pm_path)
        .expect("starter product_mappings.toml must parse");
    if let Err(problems) = cfg.validate_items() {
        panic!(
            "starter/config/product_mappings.toml is not total:\n  {}",
            problems.join("\n  ")
        );
    }

    let chart = ChartOfAccounts::from_standard_accounts();
    let raw: toml::Value = toml::from_str(&fs::read_to_string(&pm_path).unwrap()).unwrap();

    let mut referenced: BTreeSet<String> = BTreeSet::new();
    if let Some(products) = raw.get("products").and_then(toml::Value::as_table) {
        for prod in products.values() {
            if let Some(accounts) = prod.get("accounts").and_then(toml::Value::as_table) {
                for v in accounts.values() {
                    if let Some(code) = v.as_str()
                        && code != "unassigned"
                    {
                        referenced.insert(code.to_string());
                    }
                }
            }
        }
    }
    if let Some(accounts) = raw
        .get("alm")
        .and_then(|v| v.get("accounts"))
        .and_then(toml::Value::as_table)
    {
        for v in accounts.values() {
            if let Some(code) = v.as_str()
                && code != "unassigned"
            {
                referenced.insert(code.to_string());
            }
        }
    }
    if let Some(items) = raw.get("items").and_then(toml::Value::as_array) {
        for item in items {
            if let Some(code) = item.get("account").and_then(toml::Value::as_str)
                && code != "unassigned"
            {
                referenced.insert(code.to_string());
            }
        }
    }
    if let Some(pres) = raw.get("presentation").and_then(toml::Value::as_array) {
        for p in pres {
            if let Some(code) = p.get("account").and_then(toml::Value::as_str) {
                referenced.insert(code.to_string());
            }
        }
    }

    let missing: Vec<&str> = referenced
        .iter()
        .map(String::as_str)
        .filter(|code| chart.get_by_code(code).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "starter/config/product_mappings.toml references accounts missing from ChartOfAccounts: {missing:?}"
    );
}

#[test]
fn starter_kit_runs_and_inspects_from_unrelated_cwd() {
    let data_dir = starter_root().join("data");
    let config_path = data_dir.join("sample_runs/starter_smoke.json");
    let out_dir = tempfile::tempdir().unwrap();
    let unrelated_cwd = tempfile::tempdir().unwrap();

    let run_out = Command::new(engine_bin())
        .current_dir(unrelated_cwd.path())
        .env("RIPS_DATA_DIR", &data_dir)
        .args([
            "run",
            "--config",
            config_path.to_str().unwrap(),
            "--output-dir",
            out_dir.path().to_str().unwrap(),
            "--dry-run",
            "--write-monthly-json",
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "starter_smoke run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );

    let man = load_single_manifest(out_dir.path());
    assert_eq!(man["total_policies"], 4);
    assert_eq!(man["successful_policies"], 4);
    assert_eq!(man["failed_policies"], 0);
    assert!(
        man["blocks_processed"].as_u64().unwrap_or(0) > 0,
        "expected non-zero blocks_processed"
    );
    let monthly_path = fs::read_dir(out_dir.path().join("runs"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("_monthly.json"))
        })
        .expect("expected *_monthly.json output");
    let monthly: Value = serde_json::from_str(&fs::read_to_string(monthly_path).unwrap()).unwrap();
    assert!(
        monthly.as_object().is_some_and(|o| !o.is_empty())
            || monthly.as_array().is_some_and(|a| !a.is_empty()),
        "expected non-empty monthly projection output"
    );
    assert!(
        man["account_mapping_hash"].as_str().is_some(),
        "expected account_mapping_hash in manifest"
    );

    // Every rate table consumed by the starter run must be clean synthetic.
    let rate_hashes = man["rate_table_hashes"]
        .as_object()
        .expect("rate_table_hashes object");
    assert!(
        !rate_hashes.is_empty(),
        "expected non-empty rate_table_hashes"
    );
    let forbidden = ["cso", "iam", "soa", "mp_2014", "scale_g2"];
    for key in rate_hashes.keys() {
        let lower = key.to_ascii_lowercase();
        for tok in forbidden {
            assert!(
                !lower.contains(tok),
                "unexpected non-synthetic table token '{tok}' in starter rate_table_hashes key '{key}'"
            );
        }
    }

    let inspect_out = Command::new(engine_bin())
        .current_dir(unrelated_cwd.path())
        .env("RIPS_DATA_DIR", &data_dir)
        .args(["inspect", "--output-dir", out_dir.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        inspect_out.status.success(),
        "starter inspect failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&inspect_out.stdout),
        String::from_utf8_lossy(&inspect_out.stderr)
    );

    let catalog: Value = serde_json::from_slice(&inspect_out.stdout).expect("valid inspect JSON");
    assert!(
        catalog["products"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "expected non-empty products"
    );
    assert!(
        catalog["rate_tables"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "expected non-empty rate_tables"
    );
    assert!(catalog["items"].is_object(), "expected items inventory");
    assert!(
        catalog["presentation"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "expected non-empty presentation rules"
    );
}
