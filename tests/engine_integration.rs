//! Integration tests for the rips-engine binary.
//!
//! These tests verify that the engine binary produces valid JSON-lines
//! output that the Go server can parse. They exercise the full pipeline:
//! config → contract loading → product discovery → projection → progress events.
//!
//! Most of them need nothing but the built binary. Four do a **full run**, and
//! a full run writes projection transactions, so they need a reachable
//! ClickHouse; without credentials the engine falls back to `localhost` and
//! exits 1. Those four carry `#[ignore = "requires live ClickHouse…"]`, the
//! same convention `insurance-core/tests/database_integration.rs` uses, so the
//! suite passes on a machine with no `.env` and CI can run it with no services.
//! Run them with `cargo test --test engine_integration -- --ignored` against
//! configured remote instances (root `AGENTS.md` §6).

mod common;

#[cfg(test)]
mod tests {
    use super::common;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    fn project_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn engine_binary() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_rips-engine"))
    }

    fn write_temp_config(config: &serde_json::Value) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::with_suffix(".json").unwrap();
        std::fs::write(file.path(), serde_json::to_string_pretty(config).unwrap()).unwrap();
        file
    }

    fn find_run_completed_event(stdout: &str) -> serde_json::Value {
        stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("run_completed"))
            .unwrap_or_else(|| panic!("no run_completed event found in stdout:\n{stdout}"))
    }

    fn assert_additive_timing(run_completed: &serde_json::Value) {
        let timing = run_completed
            .get("timing")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("run_completed missing timing object: {run_completed}"));
        let mut keys: Vec<&str> = timing.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "data_loading_ms",
                "ledger_write_ms",
                "output_ms",
                "projection_ms",
                "reconcile_ms",
                "reserve_ms",
                "setup_ms",
                "teardown_ms",
            ],
            "unexpected TimingBreakdown key set: {timing:?}"
        );
        let u64_field = |k: &str| -> u64 {
            timing
                .get(k)
                .and_then(|v| v.as_u64())
                .unwrap_or_else(|| panic!("timing.{k} must be a non-negative integer: {timing:?}"))
        };
        let data_loading_ms = u64_field("data_loading_ms");
        let setup_ms = u64_field("setup_ms");
        let projection_ms = u64_field("projection_ms");
        let reserve_ms = u64_field("reserve_ms");
        let reconcile_ms = u64_field("reconcile_ms");
        let output_ms = u64_field("output_ms");
        let ledger_write_ms = u64_field("ledger_write_ms");
        let teardown_ms = u64_field("teardown_ms");

        let elapsed_ms = run_completed
            .get("elapsed_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| panic!("run_completed missing elapsed_ms: {run_completed}"));
        let additive_sum =
            data_loading_ms + setup_ms + projection_ms + reconcile_ms + output_ms + teardown_ms;
        assert!(
            additive_sum <= elapsed_ms,
            "additive phase sum ({additive_sum}) exceeded elapsed_ms ({elapsed_ms}): {timing:?}"
        );
        assert!(
            reserve_ms <= projection_ms,
            "reserve_ms ({reserve_ms}) exceeded projection_ms ({projection_ms}): {timing:?}"
        );
        assert!(
            ledger_write_ms <= output_ms,
            "ledger_write_ms ({ledger_write_ms}) exceeded output_ms ({output_ms}): {timing:?}"
        );
    }

    fn assert_assurance_timing(
        run_completed: &serde_json::Value,
        expect_accounting_retained: bool,
    ) {
        let a = run_completed
            .get("assurance_timing")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("missing assurance_timing: {run_completed}"));
        let mut keys: Vec<&str> = a.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "capture_cpu_method",
                "capture_worker_elapsed_ms",
                "cpu_clock",
                "families",
                "post_march_cpu_ms",
                "post_march_wall_ms",
                "teardown_post_output_cpu_ms",
                "teardown_post_output_wall_ms",
                "teardown_pre_output_cpu_ms",
                "teardown_pre_output_wall_ms",
            ]
        );
        assert_eq!(a["cpu_clock"], "thread_cpu_time");
        assert_eq!(a["capture_cpu_method"], "external_profile");
        let fams = a["families"].as_object().expect("families object");
        let mut fkeys: Vec<&str> = fams.keys().map(String::as_str).collect();
        fkeys.sort_unstable();
        assert_eq!(
            fkeys,
            vec![
                "accounting",
                "asset",
                "contract_value",
                "population",
                "reinsurance",
                "reserve_coverage",
            ]
        );
        let timing = &run_completed["timing"];
        assert!(
            a["post_march_wall_ms"].as_u64().unwrap() <= timing["reconcile_ms"].as_u64().unwrap()
        );
        assert!(
            a["teardown_pre_output_wall_ms"].as_u64().unwrap()
                + a["teardown_post_output_wall_ms"].as_u64().unwrap()
                <= timing["teardown_ms"].as_u64().unwrap() + 1
        );
        if expect_accounting_retained {
            assert!(
                !fams["accounting"]["retained"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn engine_legacy_csv_produces_valid_progress_events() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 12,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        });

        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            output.status.success(),
            "Engine failed with exit code {:?}\nstderr: {}",
            output.status.code(),
            stderr
        );

        // Parse all JSON-lines events
        let events: Vec<serde_json::Value> = stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                serde_json::from_str(l)
                    .unwrap_or_else(|e| panic!("Invalid JSON line: {}\nLine: {}", e, l))
            })
            .collect();

        assert!(!events.is_empty(), "No progress events emitted");

        // Verify event sequence
        let types: Vec<String> = events
            .iter()
            .filter_map(|v| v.get("type")?.as_str().map(|s| s.to_string()))
            .collect();

        // Engine emits phase events during data loading before run_started
        assert!(
            types.contains(&"run_started".to_string()),
            "Should have run_started event. Types: {:?}",
            types
        );

        assert!(
            types.contains(&"phase".to_string()),
            "Should have phase events"
        );

        let last_type = types.last().map(|s| s.as_str());
        assert!(
            last_type == Some("run_completed") || last_type == Some("run_failed"),
            "Last event must be run_completed or run_failed, got {:?}",
            last_type
        );

        // Verify run_started has expected fields
        let run_started = events
            .iter()
            .find(|e| e.get("type").and_then(|t| t.as_str()) == Some("run_started"))
            .expect("Should have a run_started event");
        assert!(
            run_started.get("run_id").is_some(),
            "run_started missing run_id"
        );
        assert!(
            run_started.get("total_policies").is_some(),
            "run_started missing total_policies"
        );
        assert!(
            run_started.get("total_blocks").is_some(),
            "run_started missing total_blocks"
        );

        // Verify run_completed has expected fields
        let completed = events
            .iter()
            .find(|e| e.get("type").and_then(|t| t.as_str()) == Some("run_completed"))
            .expect("Should have a run_completed event");
        assert!(
            completed.get("status").is_some(),
            "run_completed missing status"
        );
        assert!(
            completed.get("total_policies").is_some(),
            "run_completed missing total_policies"
        );
        assert!(
            completed.get("blocks_processed").is_some(),
            "run_completed missing blocks_processed"
        );
        assert_additive_timing(completed);
        assert_assurance_timing(completed, false);
    }

    #[test]
    fn engine_inforce_csv_produces_valid_progress_events() {
        // Use the legacy contracts.csv but auto-discover products (empty products list).
        // This tests the auto-discovery path. (The COI rate manual now covers the
        // full SPF/PF/NS/PSM/SM class ladder, so inforce/policies.csv with its PF
        // policies would also resolve; legacy contracts keep this test minimal.)
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01
        });

        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            output.status.success(),
            "Engine failed with exit code {:?}\nstderr: {}",
            output.status.code(),
            stderr
        );

        // Parse events
        let events: Vec<serde_json::Value> = stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();

        let types: Vec<&str> = events
            .iter()
            .filter_map(|v| v.get("type")?.as_str())
            .collect();

        // Inforce CSV has policy_id header → detected as inforce format
        // With products: ["ul_standard"], only UL policies are projected
        assert!(
            types.contains(&"run_started"),
            "Expected run_started event. Types: {:?}",
            types
        );
        assert!(
            types.contains(&"run_completed"),
            "Expected run_completed event. Types: {:?}",
            types
        );

        // Verify run_started has policies loaded via auto-discovery
        if let Some(started) = events
            .iter()
            .find(|e| e.get("type").and_then(|t| t.as_str()) == Some("run_started"))
        {
            let total = started
                .get("total_policies")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            assert!(
                total > 0,
                "Expected policies from auto-discovered product, got 0"
            );
        }
    }

    #[test]
    fn engine_block_month_results_have_expected_fields() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        });

        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");

        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(
            output.status.success(),
            "Engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // Find block_month_result events
        let block_results: Vec<serde_json::Value> = stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .filter(|v: &serde_json::Value| {
                v.get("type")
                    .and_then(|t| t.as_str())
                    .map(|t| t == "block_month_result")
                    .unwrap_or(false)
            })
            .collect();

        assert!(
            !block_results.is_empty(),
            "Expected block_month_result events"
        );

        // Verify all fields the Go server expects are present
        let expected_fields = [
            "block_id",
            "month",
            "credited_rate",
            "earned_rate",
            "total_account_value",
            "policy_count",
            "premiums_received",
            "death_claims_paid",
            "surrender_benefits_paid",
            "expenses_paid",
            "net_cash_flow",
            "asset_market_value",
            "policy_loans",
            "realized_gains",
        ];

        for result in &block_results {
            for field in &expected_fields {
                assert!(
                    result.get(field).is_some(),
                    "block_month_result missing field '{}' in: {}",
                    field,
                    result
                );
            }

            // Verify types are numbers (not strings)
            assert!(
                result.get("month").unwrap().is_number(),
                "month should be a number"
            );
            assert!(
                result.get("total_account_value").unwrap().is_number(),
                "total_account_value should be a number"
            );
            assert!(
                result.get("policy_count").unwrap().is_number(),
                "policy_count should be a number"
            );
        }
    }

    /// End-to-end check that the outer-loop `lapse_scale` override flows through
    /// to the projection. The `ul_standard` best-estimate basis is wired to the
    /// `lapse_simple` rate table ((11 - policy_year)%), so surrenders are
    /// non-zero; doubling the lapse rate must materially increase surrender
    /// benefits paid. `--dry-run` still emits `block_month_result` events.
    #[test]
    fn engine_lapse_scale_increases_surrenders() {
        fn total_surrenders(config: &serde_json::Value) -> f64 {
            let config_file = write_temp_config(config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .filter_map(|v| v.get("surrender_benefits_paid").and_then(|s| s.as_f64()))
                .sum()
        }

        let base = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 12,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        });
        let mut scaled = base.clone();
        scaled["lapse_scale"] = serde_json::json!(2.0);

        let base_surr = total_surrenders(&base);
        let scaled_surr = total_surrenders(&scaled);

        // lapse_simple must actually produce surrenders on the baseline run...
        assert!(
            base_surr > 0.0,
            "expected non-zero baseline surrenders from lapse_simple, got {base_surr}"
        );
        // ...and doubling the lapse rate must materially increase them, proving
        // the lapse_scale override reaches the outer projection. Empirically the
        // ratio is ~2x; 1.3x is a robust lower bound.
        assert!(
            scaled_surr > base_surr * 1.3,
            "lapse_scale=2.0 should raise surrenders well above baseline: \
             base={base_surr:.2}, scaled={scaled_surr:.2}"
        );
    }

    /// `credited_rate_override` is authored as a percentage (`4.0` = 4%). The
    /// engine must credit at the decimal rate (0.04), not the raw 4.0 (400%).
    /// Guards the percentage->decimal conversion across the composable crediting
    /// path (build_strategies / apply_assumption_overrides).
    #[test]
    fn engine_credited_rate_override_is_percentage_not_decimal() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 12,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "credited_rate_override": 4.0
        });
        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        assert!(
            output.status.success(),
            "Engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let rates: Vec<f64> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
            .filter_map(|v| v.get("credited_rate").and_then(|r| r.as_f64()))
            .collect();

        assert!(!rates.is_empty(), "expected block_month_result events");
        for r in &rates {
            assert!(
                (r - 0.04).abs() < 1e-9,
                "credited_rate_override 4.0 should credit at 0.04 (4%), got {r} \
                 (a raw 4.0 here would mean the 100x unit bug regressed)"
            );
        }
    }

    #[test]
    fn engine_inspect_produces_valid_json_catalog() {
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine inspect");

        assert!(
            output.status.success(),
            "Inspect failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);

        // Should be valid JSON (single blob, not JSON-lines)
        let catalog: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "Invalid JSON from inspect: {}\nOutput: {}",
                e,
                &stdout[..stdout.len().min(500)]
            )
        });

        // Verify expected top-level keys
        assert!(
            catalog.get("products").is_some(),
            "Catalog missing 'products'"
        );
        assert!(
            catalog.get("rate_tables").is_some(),
            "Catalog missing 'rate_tables'"
        );
        assert!(
            catalog.get("file_hashes").is_some(),
            "Catalog missing 'file_hashes'"
        );

        // Products should include ul_standard
        let products = catalog.get("products").unwrap().as_array().unwrap();
        assert!(
            !products.is_empty(),
            "Expected at least one product in catalog"
        );
    }

    // ── Reinvestment config (spec/reinvest-config PR-2) ──────────────

    /// REQ-012: a `reinvestment` section on a simple-asset-model run must be a
    /// validation error, not a silent no-op — single-projection path.
    #[test]
    fn engine_reinvestment_requires_bond_portfolio() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            // asset_model defaults to "simple" — the section below must error.
            "reinvestment": {
                "default": {
                    "cash_target": { "MonthsOfOutflow": { "months": 3.0 } },
                    "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                    "purchase_rating": "2",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 10000.0
                }
            }
        });
        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success(),
            "run must fail when reinvestment is configured without bond_portfolio"
        );
        assert_eq!(output.status.code(), Some(1), "expected exit code 1");
        assert!(
            stdout.contains("\"type\":\"validation_error\"") && stdout.contains("bond_portfolio"),
            "expected a bond_portfolio validation_error: {stdout}"
        );
    }

    /// Same misconfig on the scenario-sweep path (REQ-022 both-paths gate):
    /// `run-scenarios` must reach the shared check and fail identically.
    #[test]
    fn engine_reinvestment_misconfig_errors_on_scenario_path() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "reinvestment": {
                "default": {
                    "cash_target": { "Fixed": 1000.0 },
                    "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                    "purchase_rating": "2",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 0.0
                }
            }
        });
        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run-scenarios",
                "--config",
                config_file.path().to_str().unwrap(),
                "--scenario-dir",
                "scenarios/airg-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success(),
            "run-scenarios must fail on the same misconfig as run: {stdout}"
        );
        assert!(
            stdout.contains("\"type\":\"validation_error\"") && stdout.contains("bond_portfolio"),
            "expected a bond_portfolio validation_error on the scenario path: {stdout}"
        );
    }

    /// NFR-002 behavioral gate: a configured strategy must measurably change
    /// reinvestment behavior vs the legacy threshold. Baseline (no section)
    /// invests surplus cash above the legacy $1,000 threshold into bonds; a
    /// huge Fixed cash target means *nothing* is ever invested, so earned
    /// rates / asset market values must diverge.
    #[test]
    fn engine_reinvestment_strategy_changes_asset_behavior() {
        fn asset_series(config: &serde_json::Value) -> Vec<(f64, f64)> {
            let config_file = write_temp_config(config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .map(|v| {
                    (
                        v.get("earned_rate").and_then(|r| r.as_f64()).unwrap(),
                        v.get("asset_market_value")
                            .and_then(|r| r.as_f64())
                            .unwrap(),
                    )
                })
                .collect()
        }

        let base = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 24,
            "parallel": false,
            "premium_factor": 0.02,
            "products": ["ul_standard"],
            "asset_model": "bond_portfolio"
        });
        let mut configured = base.clone();
        configured["reinvestment"] = serde_json::json!({
            "default": {
                // Cash target far above anything the block accumulates:
                // surplus is never invested (vs legacy $1,000 threshold).
                "cash_target": { "Fixed": 1e12 },
                "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                "purchase_rating": "2",
                "purchase_asset_class": "Corporate",
                "minimum_cash": 0.0
            }
        });

        let base_series = asset_series(&base);
        let configured_series = asset_series(&configured);

        assert!(
            !base_series.is_empty(),
            "expected block_month_result events"
        );
        assert_eq!(
            base_series.len(),
            configured_series.len(),
            "both runs should emit the same number of block-months"
        );
        assert_ne!(
            base_series, configured_series,
            "a configured reinvestment strategy must change asset behavior \
             relative to the legacy threshold (identical series ⇒ the config \
             never reached BondPortfolioAssetModel)"
        );
    }

    // ── Dynamic allocation (spec/reinvest-dynamic-strategy R6) ──────────

    /// Run the engine and collect the per-block-month asset series (earned
    /// rate + market value), keyed by `(block_id, month)` and sorted so the
    /// comparison is insensitive to the non-deterministic block emission
    /// order. Shared by the dynamic-allocation e2es.
    fn dynamic_asset_series(config: &serde_json::Value) -> Vec<((String, u64), (u64, u64))> {
        let config_file = write_temp_config(config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();
        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        assert!(
            output.status.success(),
            "Engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut series: Vec<((String, u64), (u64, u64))> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
            .map(|v| {
                let block = v
                    .get("block_id")
                    .and_then(|b| b.as_str())
                    .unwrap()
                    .to_string();
                let month = v.get("month").and_then(|m| m.as_u64()).unwrap();
                // Compare exact bits so "byte-identical" is literal.
                let er = v.get("earned_rate").and_then(|r| r.as_f64()).unwrap();
                let mv = v
                    .get("asset_market_value")
                    .and_then(|r| r.as_f64())
                    .unwrap();
                ((block, month), (er.to_bits(), mv.to_bits()))
            })
            .collect();
        series.sort_by(|a, b| a.0.cmp(&b.0));
        series
    }

    fn dynamic_base_config() -> serde_json::Value {
        serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 24,
            "parallel": false,
            "premium_factor": 0.02,
            "products": ["ul_standard"],
            "asset_model": "bond_portfolio",
            "reinvestment": {
                "default": {
                    // Zero cash target ⇒ all surplus is invested, so the
                    // purchase tenor (and any dynamic tilt of it) bites.
                    "cash_target": { "Fixed": 0.0 },
                    "allocation": [ { "tenor_months": 120, "weight": 1.0 } ],
                    "purchase_rating": "2",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 0.0
                }
            }
        })
    }

    /// REQ-510/511/541: an always-matching scenario rule replaces the default
    /// ladder for every purchase month — new money goes to a different tenor,
    /// so the asset series diverges from the static-ladder run, and the audit
    /// label surfaces the `dynamic=` annotation.
    #[test]
    fn engine_dynamic_rule_tilts_purchases_and_surfaces_label() {
        let static_cfg = dynamic_base_config();
        let mut dynamic_cfg = dynamic_base_config();
        dynamic_cfg["reinvestment"]["dynamic"] = serde_json::json!({
            "rules": [
                {
                    "name": "always_short",
                    // rate_level is always > -1.0 ⇒ this rule fires every month.
                    "when": { "metric": "rate_level", "op": "gt", "threshold": -1.0 },
                    "allocation": [ { "tenor_months": 24, "weight": 1.0 } ]
                }
            ]
        });

        let static_series = dynamic_asset_series(&static_cfg);
        let dynamic_series = dynamic_asset_series(&dynamic_cfg);
        assert!(
            !static_series.is_empty(),
            "expected block_month_result events"
        );
        assert_eq!(static_series.len(), dynamic_series.len());
        assert_ne!(
            static_series, dynamic_series,
            "an always-firing rule routing purchases to a different tenor must \
             change asset behavior (identical ⇒ the dynamic ladder never \
             reached the purchase loop)"
        );

        // Label surfacing (REQ-541): the per-group progress line carries the
        // `dynamic=` annotation.
        let config_file = write_temp_config(&dynamic_cfg);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();
        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("dynamic=1rules"),
            "expected dynamic label annotation in progress output: {stdout}"
        );
    }

    /// NFR-001: a `dynamic` block whose rule never matches and which has no
    /// duration targeting resolves to the default ladder every month — the
    /// run is byte-identical to the static config with no `dynamic` key.
    #[test]
    fn engine_dynamic_no_match_is_byte_identical_to_static() {
        let static_cfg = dynamic_base_config();
        let mut inert_cfg = dynamic_base_config();
        inert_cfg["reinvestment"]["dynamic"] = serde_json::json!({
            "rules": [
                {
                    "name": "never",
                    // rate_level never exceeds 1e9 ⇒ no match ⇒ default ladder.
                    "when": { "metric": "rate_level", "op": "gt", "threshold": 1e9 },
                    "allocation": [ { "tenor_months": 24, "weight": 1.0 } ]
                }
            ]
        });

        let static_series = dynamic_asset_series(&static_cfg);
        let inert_series = dynamic_asset_series(&inert_cfg);
        assert!(!static_series.is_empty());
        assert_eq!(
            static_series, inert_series,
            "a never-matching dynamic rule must fall back to the default ladder \
             and leave the run byte-identical (NFR-001)"
        );
    }

    /// PR-3 surfacing (REQ-030/031): a bond run with a reinvestment section
    /// emits per-group "Reinvestment[...]" progress lines (plus the unknown-
    /// override warning) and records reinvestment_modes on the run manifest.
    #[test]
    #[ignore = "requires live ClickHouse: runs the engine end to end, which writes projection transactions"]
    fn engine_reinvestment_surfaces_progress_and_manifest() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "asset_model": "bond_portfolio",
            "reinvestment": {
                "default": {
                    "cash_target": { "MonthsOfOutflow": { "months": 3.0 } },
                    "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                    "purchase_rating": "2",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 10000.0
                },
                "overrides": {
                    "no_such_product": {
                        "cash_target": { "Fixed": 1000.0 },
                        "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                        "purchase_rating": "1",
                        "purchase_asset_class": "Corporate",
                        "minimum_cash": 0.0
                    }
                }
            }
        });
        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        // No --dry-run: the manifest must be written.
        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "Engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // Progress surfacing: per-group label line + unknown-override warning.
        assert!(
            stdout.contains("Reinvestment[") && stdout.contains("months_of_outflow(3)"),
            "expected per-group reinvestment progress lines: {stdout}"
        );
        assert!(
            stdout.contains("reinvestment override 'no_such_product' matches no affinity group"),
            "expected unknown-override warning: {stdout}"
        );

        // Manifest surfacing: output/runs/{run_id}.json carries the map.
        let runs_dir = output_dir.path().join("runs");
        let manifest_path = std::fs::read_dir(&runs_dir)
            .expect("runs dir should exist")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                p.extension().map(|x| x == "json").unwrap_or(false)
                    && !p.to_string_lossy().contains("_monthly")
            })
            .expect("a run manifest should be written");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let modes = manifest
            .get("reinvestment_modes")
            .and_then(|m| m.as_object())
            .expect("manifest should carry reinvestment_modes");
        assert!(
            modes
                .values()
                .all(|v| v.as_str().unwrap().starts_with("months_of_outflow(3)")),
            "every group should record the default strategy label: {modes:?}"
        );
    }

    // ── Asset classes + PHNY (spec/reinvest-asset-classes PR-2) ──────

    fn class_reinvestment_section(entry_spread: f64) -> serde_json::Value {
        serde_json::json!({
            "default": {
                "cash_target": { "Fixed": 1000.0 },
                "allocation": [
                    { "tenor_months": 60, "weight": 1.0, "class": "hot_private" }
                ],
                "purchase_rating": "1",
                "purchase_asset_class": "Corporate",
                "minimum_cash": 0.0
            },
            "asset_classes": {
                "hot_private": {
                    "rating": "4",
                    "entry_spreads": [ { "tenor_months": 60, "spread": entry_spread } ],
                    "p_default": 0.0,
                    "recovery": 0.0,
                    "investment_expense": 0.0,
                    "liquidity_tier": "restricted"
                }
            }
        })
    }

    /// REQ-140/141: a class crossing the AG 53 net-spread threshold surfaces
    /// as PHNY progress warnings and on the manifest's phny_flags map.
    #[test]
    #[ignore = "requires live ClickHouse: runs the engine end to end, which writes projection transactions"]
    fn engine_phny_flags_surface_progress_and_manifest() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "asset_model": "bond_portfolio",
            // 5% entry spread, zero charges => net spread 5% > 3% (non-equity).
            "reinvestment": class_reinvestment_section(0.05)
        });
        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "Engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // PHNY is a warning, not an error: the run completed AND flagged.
        assert!(
            stdout.contains("PHNY[") && stdout.contains("net_spread 5% > 3%"),
            "expected PHNY progress warning: {stdout}"
        );
        // Class-bearing reinvestment label (REQ-150).
        assert!(
            stdout.contains("[hot_private]"),
            "expected class-bearing mode label: {stdout}"
        );

        let runs_dir = output_dir.path().join("runs");
        let manifest_path = std::fs::read_dir(&runs_dir)
            .expect("runs dir should exist")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                p.extension().map(|x| x == "json").unwrap_or(false)
                    && !p.to_string_lossy().contains("_monthly")
            })
            .expect("a run manifest should be written");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let flags = manifest
            .get("phny_flags")
            .and_then(|m| m.as_object())
            .expect("manifest should carry phny_flags");
        assert!(
            flags.keys().all(|k| k.contains("hot_private@60mo"))
                && flags
                    .values()
                    .all(|v| v.as_str().unwrap() == "net_spread 5% > 3%"),
            "unexpected phny_flags: {flags:?}"
        );
    }

    /// Class-dimensioned purchases must change asset behavior vs the same
    /// ladder with a legacy bucket (entry spread reaches coupon income).
    #[test]
    fn engine_class_ladder_diverges_from_legacy_ladder() {
        fn series(config: &serde_json::Value) -> Vec<(String, u64, f64, f64)> {
            let config_file = write_temp_config(config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            // Keyed + sorted by (block_id, month): block emission order is
            // not stable across runs, so positional comparison would be noise.
            let mut rows: Vec<(String, u64, f64, f64)> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .map(|v| {
                    (
                        v.get("block_id")
                            .and_then(|b| b.as_str())
                            .unwrap()
                            .to_string(),
                        v.get("month").and_then(|m| m.as_u64()).unwrap(),
                        v.get("earned_rate").and_then(|r| r.as_f64()).unwrap(),
                        v.get("asset_market_value")
                            .and_then(|r| r.as_f64())
                            .unwrap(),
                    )
                })
                .collect();
            rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
            rows
        }

        let base = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 24,
            "parallel": false,
            "premium_factor": 0.02,
            "products": ["ul_standard"],
            "asset_model": "bond_portfolio"
        });

        // Same ladder, legacy bucket (no class).
        let mut legacy = base.clone();
        legacy["reinvestment"] = serde_json::json!({
            "default": {
                "cash_target": { "Fixed": 1000.0 },
                "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                "purchase_rating": "1",
                "purchase_asset_class": "Corporate",
                "minimum_cash": 0.0
            }
        });
        // Same ladder, class bucket with a 5% entry spread.
        let mut classed = base.clone();
        classed["reinvestment"] = class_reinvestment_section(0.05);

        let legacy_series = series(&legacy);
        let classed_series = series(&classed);
        assert!(!legacy_series.is_empty());
        assert_eq!(legacy_series.len(), classed_series.len());
        assert_ne!(
            legacy_series, classed_series,
            "a 5% class entry spread must change earned-rate/market-value \
             series vs the same legacy ladder"
        );
    }

    /// NFR-002 pin (defect fix, e2e): a strategy replicating the legacy
    /// ladder + threshold reproduces the no-section run exactly.
    #[test]
    fn engine_legacy_replica_strategy_matches_no_section_run() {
        fn series(config: &serde_json::Value) -> Vec<(String, u64, f64, f64)> {
            let config_file = write_temp_config(config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            // Keyed + sorted by (block_id, month): block emission order is
            // not stable across runs, so positional comparison would be noise.
            let mut rows: Vec<(String, u64, f64, f64)> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .map(|v| {
                    (
                        v.get("block_id")
                            .and_then(|b| b.as_str())
                            .unwrap()
                            .to_string(),
                        v.get("month").and_then(|m| m.as_u64()).unwrap(),
                        v.get("earned_rate").and_then(|r| r.as_f64()).unwrap(),
                        v.get("asset_market_value")
                            .and_then(|r| r.as_f64())
                            .unwrap(),
                    )
                })
                .collect();
            rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
            rows
        }

        let base = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 24,
            "parallel": false,
            "premium_factor": 0.02,
            "products": ["ul_standard"],
            "asset_model": "bond_portfolio"
        });
        let mut replica = base.clone();
        // Exactly the legacy behavior: Fixed($1,000) cash target = legacy
        // threshold; ladder in the legacy walk order; model-default rating
        // and class. Bitwise-identical aggregates expected.
        replica["reinvestment"] = serde_json::json!({
            "default": {
                "cash_target": { "Fixed": 1000.0 },
                "allocation": [
                    { "tenor_months": 60,  "weight": 0.40 },
                    { "tenor_months": 120, "weight": 0.30 },
                    { "tenor_months": 24,  "weight": 0.20 },
                    { "tenor_months": 360, "weight": 0.10 }
                ],
                "purchase_rating": "1",
                "purchase_asset_class": "Corporate",
                "minimum_cash": 0.0
            }
        });

        let no_section = series(&base);
        let replica_series = series(&replica);
        assert!(!no_section.is_empty());
        assert_eq!(
            no_section, replica_series,
            "legacy-replica strategy must reproduce the no-section run exactly"
        );
    }

    /// REQ-143: the scenario-sweep path runs the same PHNY evaluation.
    #[test]
    fn engine_phny_flags_on_scenario_path() {
        let config = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 6,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"],
            "asset_model": "bond_portfolio",
            "reinvestment": class_reinvestment_section(0.05)
        });
        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run-scenarios",
                "--config",
                config_file.path().to_str().unwrap(),
                "--scenario-dir",
                "scenarios/airg-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "run-scenarios failed: {}\n{stdout}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("PHNY[") && stdout.contains("net_spread 5% > 3%"),
            "expected PHNY progress warning on the scenario path: {stdout}"
        );
    }

    // ── Scenario yields (spec/reinvest-scenario-yields PR-2) ─────────

    /// R3 NFR-001 inert-beta gate: on the static-spread binary path the
    /// credit delta is 0, so a beta-bearing config must be byte-identical
    /// to its beta-0 twin per (block_id, month).
    #[test]
    fn engine_inert_beta_is_byte_identical_to_beta_zero() {
        fn series(config: &serde_json::Value) -> Vec<(String, u64, f64, f64)> {
            let config_file = write_temp_config(config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut rows: Vec<(String, u64, f64, f64)> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .map(|v| {
                    (
                        v.get("block_id")
                            .and_then(|b| b.as_str())
                            .unwrap()
                            .to_string(),
                        v.get("month").and_then(|m| m.as_u64()).unwrap(),
                        v.get("earned_rate").and_then(|r| r.as_f64()).unwrap(),
                        v.get("asset_market_value")
                            .and_then(|r| r.as_f64())
                            .unwrap(),
                    )
                })
                .collect();
            rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
            rows
        }

        fn config(beta: f64) -> serde_json::Value {
            serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": "contracts/contracts.csv",
                "projection_months": 24,
                "parallel": false,
                "premium_factor": 0.02,
                "products": ["ul_standard"],
                "asset_model": "bond_portfolio",
                "reinvestment": {
                    "default": {
                        "cash_target": { "Fixed": 1000.0 },
                        "allocation": [
                            { "tenor_months": 60, "weight": 1.0, "class": "private" }
                        ],
                        "purchase_rating": "1",
                        "purchase_asset_class": "Corporate",
                        "minimum_cash": 0.0
                    },
                    "asset_classes": {
                        "private": {
                            "rating": "3",
                            "entry_spreads": [ { "tenor_months": 60, "spread": 0.02 } ],
                            "p_default": 0.01,
                            "recovery": 0.5,
                            "investment_expense": 0.002,
                            "liquidity_tier": "restricted",
                            "spread_beta": beta
                        }
                    }
                }
            })
        }

        let with_beta = series(&config(1.0));
        let beta_zero = series(&config(0.0));
        assert!(!with_beta.is_empty());
        assert_eq!(
            with_beta, beta_zero,
            "static-spread path: beta must be inert (delta = 0)"
        );
    }

    /// R3 REQ-230/231: a NAER basis whose charges diverge from the
    /// allocation-weighted class charges surfaces a consistency warning
    /// through the binary — and the run still completes.
    #[test]
    fn engine_naer_consistency_warning_surfaces() {
        // ul_naer_demo's bundle carries default_charge 0.0010 /
        // expense_charge 0.0010; this class mix is 0.0050 / 0.0050 —
        // both sides diverge by 0.0040 > 25 bps.
        let config = serde_json::json!({
            "projection_date": "2025-12-31",
            "contract_file": "contracts/naer_demo.csv",
            "projection_months": 24,
            "parallel": false,
            "products": ["ul_naer_demo"],
            "asset_model": "bond_portfolio",
            "inner_loop": { "frequency": "Annual", "bases": ["best_estimate"] },
            "reinvestment": {
                "default": {
                    "cash_target": { "Fixed": 1000.0 },
                    "allocation": [
                        { "tenor_months": 60, "weight": 1.0, "class": "private" }
                    ],
                    "purchase_rating": "1",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 0.0
                },
                "asset_classes": {
                    "private": {
                        "rating": "3",
                        "entry_spreads": [ { "tenor_months": 60, "spread": 0.02 } ],
                        "p_default": 0.01,
                        "recovery": 0.5,
                        "investment_expense": 0.005,
                        "liquidity_tier": "restricted"
                    }
                }
            }
        });
        let config_file = write_temp_config(&config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();

        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "NAER warning must never fail the run: {}\n{stdout}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("NAER consistency") && stdout.contains("default_charge"),
            "expected a NAER consistency warning: {stdout}"
        );
        assert!(
            stdout.contains("expense_charge"),
            "both sides diverge here: {stdout}"
        );
    }

    // ── Cash-flow structures (spec/reinvest-cash-flow-structures PR-2) ──

    /// R4 gates: explicit bullet ≡ structure-key-absent (bitwise, NFR-001),
    /// and each structure (floating / PIK / amortizing) diverges from the
    /// bullet baseline through the full binary (NFR-002).
    #[test]
    fn engine_cash_flow_structures_gates() {
        fn series(reinvestment: serde_json::Value) -> Vec<(String, u64, f64, f64)> {
            let config = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": "contracts/contracts.csv",
                "projection_months": 24,
                "parallel": false,
                "premium_factor": 0.02,
                "products": ["ul_standard"],
                "asset_model": "bond_portfolio",
                "reinvestment": reinvestment
            });
            let config_file = write_temp_config(&config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut rows: Vec<(String, u64, f64, f64)> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .map(|v| {
                    (
                        v.get("block_id")
                            .and_then(|b| b.as_str())
                            .unwrap()
                            .to_string(),
                        v.get("month").and_then(|m| m.as_u64()).unwrap(),
                        v.get("earned_rate").and_then(|r| r.as_f64()).unwrap(),
                        v.get("asset_market_value")
                            .and_then(|r| r.as_f64())
                            .unwrap(),
                    )
                })
                .collect();
            rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
            rows
        }

        fn reinvestment(
            structure: Option<serde_json::Value>,
            pik: Option<serde_json::Value>,
        ) -> serde_json::Value {
            let mut class = serde_json::json!({
                "rating": "3",
                "entry_spreads": [ { "tenor_months": 60, "spread": 0.02 } ],
                "p_default": 0.01,
                "recovery": 0.5,
                "investment_expense": 0.002,
                "liquidity_tier": "restricted"
            });
            if let Some(st) = structure {
                class["structure"] = st;
            }
            if let Some(p) = pik {
                class["pik"] = p;
            }
            serde_json::json!({
                "default": {
                    "cash_target": { "Fixed": 1000.0 },
                    "allocation": [
                        { "tenor_months": 60, "weight": 1.0, "class": "private" }
                    ],
                    "purchase_rating": "1",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 0.0
                },
                "asset_classes": { "private": class }
            })
        }

        let bullet_absent = series(reinvestment(None, None));
        assert!(!bullet_absent.is_empty());

        // (a) NFR-001: explicit bullet ≡ structure-key-absent, bitwise.
        let bullet_explicit = series(reinvestment(
            Some(serde_json::json!({ "kind": "bullet" })),
            None,
        ));
        assert_eq!(
            bullet_absent, bullet_explicit,
            "explicit bullet must be the identity"
        );

        // (b) Floating diverges (initial coupon prices off the short rate).
        let floating = series(reinvestment(
            Some(serde_json::json!({ "kind": "floating", "reset_interval_months": 1 })),
            None,
        ));
        assert_ne!(bullet_absent, floating, "floating must diverge from bullet");

        // (c) PIK diverges (capitalization shifts cash vs par over time).
        let pik = series(reinvestment(
            None,
            Some(serde_json::json!({ "fraction": 1.0 })),
        ));
        assert_ne!(bullet_absent, pik, "PIK must diverge from cash-pay");

        // (d) Amortizing diverges (routes to MBS; amortizes and defaults).
        let amortizing = series(reinvestment(
            Some(serde_json::json!({ "kind": "amortizing" })),
            None,
        ));
        assert_ne!(
            bullet_absent, amortizing,
            "amortizing must diverge from bullet"
        );
    }

    // ── Liquidation (spec/reinvest-liquidation PR-2) ─────────────────

    /// R5 gates: a stressed run (high lapse outflows) with MV liquidation
    /// configured diverges from its par-sale twin, realizes G/L on the
    /// block-month surface, and carries the sale=<priority> label.
    #[test]
    fn engine_liquidation_stress_gates() {
        type StressRun = (Vec<(String, u64, f64, f64)>, String, f64);
        fn run(liquidation: bool) -> StressRun {
            let mut reinvestment = serde_json::json!({
                "default": {
                    "cash_target": { "Fixed": 1000.0 },
                    "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                    "purchase_rating": "1",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 0.0
                }
            });
            if liquidation {
                reinvestment["liquidation"] =
                    serde_json::json!({ "priority": "smallest_unrealized_loss" });
            }
            let config = serde_json::json!({
                "projection_date": "2026-01-01",
                // Funded block: 100 policies with $15k FixedAccount opening AV
                // via the bucket table (the canonical opening-AV source). New
                // business now opens at zero AV, so the stress needs real
                // inforce-style funding for there to be assets to liquidate.
                "contract_file": "contracts/stress_liquidation.csv",
                "buckets_file": "inforce/stress_liquidation_buckets.csv",
                "projection_months": 24,
                "parallel": false,
                // Starved premiums + tripled lapses: monthly cash deficits.
                "premium_factor": 0.001,
                "lapse_scale": 3.0,
                "products": ["ul_standard"],
                "asset_model": "bond_portfolio",
                "reinvestment": reinvestment
            });
            let config_file = write_temp_config(&config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let mut rows: Vec<(String, u64, f64, f64)> = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .map(|v| {
                    (
                        v.get("block_id")
                            .and_then(|b| b.as_str())
                            .unwrap()
                            .to_string(),
                        v.get("month").and_then(|m| m.as_u64()).unwrap(),
                        v.get("earned_rate").and_then(|r| r.as_f64()).unwrap(),
                        v.get("asset_market_value")
                            .and_then(|r| r.as_f64())
                            .unwrap(),
                    )
                })
                .collect();
            rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
            let total_realized: f64 = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .filter_map(|v| v.get("realized_gains").and_then(|r| r.as_f64()))
                .map(f64::abs)
                .sum();
            (rows, stdout, total_realized)
        }

        let (par_rows, par_stdout, par_realized) = run(false);
        let (mv_rows, mv_stdout, mv_realized) = run(true);

        assert!(!par_rows.is_empty());
        // The legacy par arm never reports realized G/L.
        assert_eq!(par_realized, 0.0);
        assert!(!par_stdout.contains("sale="));

        // The configured arm: MV sales fire (realized G/L appears), the
        // series diverges from the par twin, the label carries sale=….
        assert!(
            mv_realized > 0.0,
            "stressed MV liquidation must realize gains/losses"
        );
        assert_ne!(par_rows, mv_rows, "MV sales must diverge from par sales");
        assert!(
            mv_stdout.contains("sale=smallest_unrealized_loss"),
            "expected the sale-priority label suffix"
        );
    }

    // ── Earned-rate data-driven golden (spec/earned-rate T-035) ──────
    // The `ul_naer_demo` product binds a `best_estimate` basis to the
    // `naer_demo_be_current` method (requires_earned_rate = true) + the
    // `ul_naer_demo_be_2025Q1` bundle (which carries a [earned_rate] NAER
    // section). These tests drive the full binary path.

    fn run_naer_demo(config: &serde_json::Value) -> std::process::Output {
        let config_file = write_temp_config(config);
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();
        Command::new(engine_binary())
            .args([
                "run",
                "--config",
                config_file.path().to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine")
    }

    /// Positive: a requires_earned_rate basis whose bundle carries
    /// [earned_rate] runs end-to-end (validation passes; the NAER series is
    /// resolved per firing and fed into inner-loop crediting).
    #[test]
    #[ignore = "requires live ClickHouse: runs the engine end to end, which writes projection transactions"]
    fn engine_naer_demo_requires_earned_rate_runs() {
        let config = serde_json::json!({
            "projection_date": "2025-12-31",
            "contract_file": "contracts/naer_demo.csv",
            "projection_months": 24,
            "parallel": false,
            "products": ["ul_naer_demo"],
            "inner_loop": { "frequency": "Annual", "bases": ["best_estimate"] }
        });
        let output = run_naer_demo(&config);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "naer_demo run should succeed; exit {:?}\nstderr: {}",
            output.status.code(),
            stderr
        );
        assert!(
            !stdout.contains("\"type\":\"validation_error\""),
            "should not emit a validation_error: {stdout}"
        );
        assert!(
            stdout.contains("\"type\":\"run_completed\"")
                || stdout.contains("\"type\":\"block_month_result\""),
            "expected the projection to run (run_completed / block_month_result): {stdout}"
        );
    }

    /// Negative: the same requires_earned_rate basis, but overridden to a
    /// bundle with NO [earned_rate] section, must emit a validation_error and
    /// exit non-zero (REQ-022 — no silent fallback).
    #[test]
    fn engine_requires_earned_rate_missing_bundle_section_errors() {
        let config = serde_json::json!({
            "projection_date": "2025-12-31",
            "contract_file": "contracts/naer_demo.csv",
            "projection_months": 24,
            "parallel": false,
            "products": ["ul_naer_demo"],
            "basis_overrides": { "best_estimate": "ul_standard_best_estimate_2025Q1" }
        });
        let output = run_naer_demo(&config);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success(),
            "run must fail when a requires_earned_rate basis has no [earned_rate]"
        );
        assert_eq!(output.status.code(), Some(1), "expected exit code 1");
        assert!(
            stdout.contains("\"type\":\"validation_error\"")
                && stdout.contains("requires an earned rate"),
            "expected an earned-rate validation_error: {stdout}"
        );
    }

    // ── Premium mode: policy item → product TOML fallback (premium-mode) ──

    /// Annual-mode policies remit the full annual premium at issue and each
    /// anniversary (policy months 1, 13, …), never at other months; a policy
    /// with a blank mode falls back to the product TOML
    /// `default_premium_mode` (ul_standard = 12 → level monthly premium).
    #[test]
    fn engine_premium_mode_annual_pays_at_anniversaries() {
        // ONE POLICY PER RUN. This test used to put both policies in a single
        // run and read their premium streams off separate blocks, because a
        // block was one product x one demographic cell and the two differed by
        // issue age. Issue #101 made a block one PRODUCT, so both policies now
        // land in the same block and their streams sum. Two runs restore the
        // separation without weakening a single assertion — they were only
        // sharing a run to save an invocation.
        let premium_stream = |premium_mode_field: &str, issue_age: u32| {
            let contracts = format!(
                "policy_id,product_id,issue_age,gender,risk_class,face_amount,\
                 annual_premium,premium_mode,issue_date\n\
                 1,ul_standard,{issue_age},M,NS,250000,3600,{premium_mode_field},2026-01-01\n"
            );
            let contract_file = tempfile::NamedTempFile::with_suffix(".csv").unwrap();
            std::fs::write(contract_file.path(), contracts).unwrap();

            let config = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": contract_file.path().to_str().unwrap(),
                "projection_months": 14,
                "parallel": false,
                "premium_factor": 0.0,
                "mortality_multiplier": 0.0,
                "lapse_scale": 0.0,
                "products": ["ul_standard"]
            });
            let config_file = write_temp_config(&config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();

            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );

            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            move |month: u64| -> f64 {
                stdout
                    .lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .find(|v| {
                        v.get("type").and_then(|t| t.as_str()) == Some("block_month_result")
                            && v.get("month").and_then(|m| m.as_u64()) == Some(month)
                    })
                    .and_then(|v| v.get("premiums_received").and_then(|p| p.as_f64()))
                    .unwrap_or_else(|| panic!("no block_month_result for month {month}"))
            }
        };

        // Explicit Annual: 3600 at months 1 and 13, nothing between.
        let annual = premium_stream("Annual", 45);
        assert!((annual(1) - 3600.0).abs() < 1e-9, "annual at issue");
        for m in 2..=12 {
            assert_eq!(annual(m), 0.0, "no premium at month {m}");
        }
        assert!(
            (annual(13) - 3600.0).abs() < 1e-9,
            "annual at first anniversary"
        );

        // Blank mode: product TOML default_premium_mode = 12 → 300/month.
        let monthly = premium_stream("", 35);
        for m in [1u64, 2, 7, 12, 13] {
            assert!(
                (monthly(m) - 300.0).abs() < 1e-9,
                "monthly fallback at month {m}"
            );
        }
    }

    // ── Endowment pre-solve (spec/workbook-solve-for PR-1) ───────────

    /// T-110 gates: a SolveToMaturity run solves each zero-premium
    /// new-business policy at setup — the progress line carries the solved
    /// annual premium and the marched month-1 premium equals solved / 12; a
    /// run without the strategy emits nothing. (The manifest field is
    /// verified in live runs; dry-run does not write a manifest.)
    #[test]
    fn engine_endowment_presolve_gates() {
        fn run(config_rel: &str) -> String {
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    common::synthetic_run_root()
                        .join(config_rel)
                        .to_str()
                        .unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).to_string()
        }

        // ── Solve run: pre-solve fires; march uses the solved premium ──
        let stdout = run("data/sample_runs/golden_solve_run.json");
        let line = stdout
            .lines()
            .find(|l| l.contains("Endowment pre-solve: 1 policy(ies) solved"))
            .unwrap_or_else(|| panic!("expected the pre-solve progress line: {stdout}"));
        // Parse "policy 1: NNNN.NN" out of the progress line.
        let solved: f64 = line
            .split("policy 1: ")
            .nth(1)
            .and_then(|rest| {
                rest.split(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .next()
            })
            .and_then(|num| num.parse().ok())
            .unwrap_or_else(|| panic!("could not parse solved premium from: {line}"));
        assert!(solved > 0.0, "solved endowment premium must be positive");
        assert!(
            ((solved * 100.0).round() / 100.0 - solved).abs() < 1e-9,
            "solved premium {solved} is not penny-snapped"
        );

        // Month-1 block premium (inforce = 1, single policy) = solved / 12.
        // (Month 0 is the no-flow inception row.)
        let month1_premium = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| {
                v.get("type").and_then(|t| t.as_str()) == Some("block_month_result")
                    && v.get("month").and_then(|m| m.as_u64()) == Some(1)
            })
            .and_then(|v| v.get("premiums_received").and_then(|p| p.as_f64()))
            .expect("month-1 block_month_result with premiums_received");
        assert!(
            (month1_premium - solved / 12.0).abs() < 0.01,
            "month-1 marched premium {month1_premium} != solved/12 = {}",
            solved / 12.0
        );

        // ── No-solve run: nothing fires ──
        let stdout = run("data/sample_runs/golden_audit_run.json");
        assert!(
            !stdout.contains("Endowment pre-solve"),
            "pre-solve must not fire without SolveToMaturity: {stdout}"
        );
    }

    /// T-111 byte-identity guard (REQ-122): projection outputs are identical
    /// with and without the emission code path active.
    ///
    /// 1. The golden solve run with trace capture ON vs OFF — the collector
    ///    exists on dry runs too (only persistence is gated), so this toggles
    ///    the `solved_endowment_premium` emission for real. Every
    ///    `block_month_result` line must be byte-identical.
    /// 2. The no-solve golden audit run still reproduces its pinned values
    ///    (the pre-solve code is inert without the strategy).
    // GMF demo golden (`ul_maturity_demo`, 100k face / 6,000 per year from 65):
    // an overfunded contract whose guaranteed track endows above face — the
    // Model Reg GMP track's pure-endowment term is live and the outer fund
    // endows 296,697.65 on a 100k specified amount. Pins the block-level facts
    // in GOLDEN.md ("GMF demo golden").
    #[test]
    fn engine_gmf_demo_golden_endows_above_face_at_360() {
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();
        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                common::synthetic_run_root()
                    .join("data/sample_runs/golden_gmf_demo_run.json")
                    .to_str()
                    .unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        assert!(
            output.status.success(),
            "Engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| l.starts_with("{\"type\":\"block_month_result\""))
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 361);
        let f = |month: usize, key: &str| -> f64 {
            rows[month][key]
                .as_f64()
                .unwrap_or_else(|| panic!("month {month}: no field {key}"))
        };
        assert!(
            rows[..360]
                .iter()
                .all(|r| r["maturity_benefits_paid"].as_f64() == Some(0.0))
        );
        // The fund climbs monotonically to the last cycle (no COI drag once
        // AV clears the face) and endows ~3× the specified amount.
        // Re-pinned under Plan 1 PR 14 onto synthetic Makeham/derived tables
        // (training-data/decisions/plan1-engine-integration-synthetic-pins.json).
        assert!((f(240, "total_account_value") - 136_289.599_315_918_57).abs() < 1e-6);
        assert!((f(359, "total_account_value") - 267_127.185_418_650_57).abs() < 1e-6);
        assert!((f(360, "maturity_benefits_paid") - 268_533.047_298_835_5).abs() < 1e-6);
        assert!((f(360, "net_cash_flow") - (-268_068.385_676_545_85)).abs() < 1e-6);
        assert_eq!(f(360, "total_account_value"), 0.0);
        assert_eq!(rows[360]["policy_count"].as_u64(), Some(0));
        assert!(f(360, "maturity_benefits_paid") > 2.6 * 100_000.0);
    }

    // Maturity golden (`ul_maturity_demo`, maturity 95): the ALM march pays
    // the endowment on the cycle that reaches maturity_age and retires the
    // contract. Pins the block-level facts in GOLDEN.md ("Maturity golden").
    #[test]
    fn engine_maturity_golden_endows_and_retires_at_360() {
        let data_dir = common::synthetic_data_dir();
        let output_dir = tempfile::tempdir().unwrap();
        let output = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                common::synthetic_run_root()
                    .join("data/sample_runs/golden_maturity_run.json")
                    .to_str()
                    .unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                output_dir.path().to_str().unwrap(),
                "--dry-run",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run rips-engine");
        assert!(
            output.status.success(),
            "Engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| l.starts_with("{\"type\":\"block_month_result\""))
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 361, "months 0..=360");
        let f = |month: usize, key: &str| -> f64 {
            rows[month][key]
                .as_f64()
                .unwrap_or_else(|| panic!("month {month}: no field {key}"))
        };

        // Nothing endows before the maturity cycle.
        assert!(
            rows[..360]
                .iter()
                .all(|r| r["maturity_benefits_paid"].as_f64() == Some(0.0)),
            "no maturity benefit before month 360"
        );
        // Re-pinned under Plan 1 PR 14 onto synthetic Makeham/derived tables
        // with clean-room `golden_maturity_nb` annual_premium = 12,000
        // (training-data/decisions/plan1-engine-integration-synthetic-pins.json).
        // The AV path climbs cleanly through m276 and remains positive at m359.
        assert!((f(359, "total_account_value") - 456_017.709_266_431_8).abs() < 1e-6);
        assert!((f(276, "total_account_value") - 282_054.367_446_915_95).abs() < 1e-6);
        // Month 360: the survivors' AV endows, nets out of the block cash flow,
        // and the contract is gone.
        assert!((f(360, "maturity_benefits_paid") - 458_537.404_745_700_25).abs() < 1e-6);
        assert!((f(360, "net_cash_flow") - (-457_595.356_980_236_3)).abs() < 1e-6);
        assert_eq!(f(360, "total_account_value"), 0.0);
        assert_eq!(rows[360]["policy_count"].as_u64(), Some(0));
        assert_eq!(rows[359]["policy_count"].as_u64(), Some(1));
        // Cash-flow identity on the maturity month.
        //
        // Rewritten 2026-09-14. `policy_charges_deducted` is NO LONGER a term:
        // a charge deducted from account value moves value between two balances
        // inside the company and pays nobody, so it never leaves the portfolio.
        // The company's own projected expense does, and is a term now — it is
        // money out the door that cannot be invested and can force an asset
        // sale. Both at once would double-count the same drain.
        //
        // `expenses_paid` stays: it is block overhead, also real money out.
        let cf = |k: &str| f(360, k);
        assert!(
            (cf("net_cash_flow")
                - (cf("premiums_received")
                    - cf("death_claims_paid")
                    - cf("surrender_benefits_paid")
                    - cf("maturity_benefits_paid")
                    - cf("expenses_paid")
                    - cf("acquisition_expense")
                    - cf("maintenance_expense")))
            .abs()
                < 1e-9
        );
        // And the charge really is out: non-zero, and not in the identity.
        assert!(cf("policy_charges_deducted") > 0.0);
    }

    #[test]
    fn engine_endowment_presolve_byte_identity() {
        fn month_lines(config_path: &Path) -> Vec<String> {
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();
            let output = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    config_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--dry-run",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine");
            assert!(
                output.status.success(),
                "Engine failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|l| l.contains("\"block_month_result\""))
                .map(str::to_string)
                .collect()
        }

        // ── Solve run: emission ON vs OFF ──
        let base_path = common::synthetic_run_root().join("data/sample_runs/golden_solve_run.json");
        let with_trace = month_lines(&base_path);

        let mut no_trace_cfg: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&base_path).unwrap()).unwrap();
        no_trace_cfg["audit"]["capture_calculation_trace"] = false.into();
        no_trace_cfg["tracestore"]["write_calculation_trace"] = false.into();
        let no_trace_file = write_temp_config(&no_trace_cfg);
        let without_trace = month_lines(no_trace_file.path());

        assert!(
            !with_trace.is_empty(),
            "expected block_month_result lines from the solve run"
        );
        assert_eq!(
            with_trace, without_trace,
            "block_month_result stream must be byte-identical with and without \
             the solved_endowment_premium emission path"
        );

        // ── No-solve golden audit run: pinned values unchanged ──
        let audit = month_lines(
            &common::synthetic_run_root().join("data/sample_runs/golden_audit_run.json"),
        );
        let field = |month: u64, key: &str| -> f64 {
            audit
                .iter()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|v| v.get("month").and_then(|m| m.as_u64()) == Some(month))
                .and_then(|v| v.get(key).and_then(|f| f.as_f64()))
                .unwrap_or_else(|| panic!("no block_month_result month {month} field {key}"))
        };
        // Golden pins from the corrected-premium engine (PR #175).
        assert!(
            (field(1, "premiums_received") - 300.0).abs() < 1e-9,
            "golden month-1 premium moved"
        );
        // Re-pinned under Plan 1 PR 14 onto synthetic Makeham/derived tables
        // (training-data/decisions/plan1-engine-integration-synthetic-pins.json).
        assert!(
            (field(240, "total_account_value") - 51_009.926_519_575_46).abs() < 1e-6,
            "golden EOM(240) account value moved: {}",
            field(240, "total_account_value")
        );
    }

    /// ENG-3 (#301): `run-scenarios` honors `lapse_scale` + composable company
    /// expenses, emits `BlockMonthResult` for scenario 0 ONLY when
    /// `scenario_count > 1`, and emits `projection_complete` exactly once.
    #[test]
    fn engine_run_scenarios_lapse_scale_and_scenario_zero_block_month_emission() {
        struct ScenarioSweepOut {
            bmr_events: Vec<serde_json::Value>,
            complete_count: usize,
            scenarios_json: serde_json::Value,
        }

        fn run_sweep(config: &serde_json::Value) -> ScenarioSweepOut {
            let config_file = write_temp_config(config);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();

            let output = Command::new(engine_binary())
                .args([
                    "run-scenarios",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--scenario-dir",
                    "scenarios/airg-sample",
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--max-scenarios",
                    "3",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine run-scenarios");

            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "run-scenarios failed: {}\n{stdout}",
                String::from_utf8_lossy(&output.stderr)
            );

            let events: Vec<serde_json::Value> = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .collect();

            let bmr_events: Vec<serde_json::Value> = events
                .iter()
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .cloned()
                .collect();

            let complete_count = events
                .iter()
                .filter(|v| {
                    v.get("type").and_then(|t| t.as_str()) == Some("phase")
                        && v.get("phase").and_then(|p| p.as_str()) == Some("projection_complete")
                })
                .count();

            let completed_ev = events
                .iter()
                .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("run_completed"))
                .expect("run_completed event must be emitted");
            assert_additive_timing(completed_ev);
            assert_assurance_timing(completed_ev, false);
            assert_eq!(
                completed_ev["timing"]["ledger_write_ms"].as_u64(),
                Some(0),
                "scenario run must report zero ledger_write_ms"
            );
            let manifest_path = completed_ev["manifest_path"].as_str().unwrap();
            let scenarios_json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();

            ScenarioSweepOut {
                bmr_events,
                complete_count,
                scenarios_json,
            }
        }

        // Single-policy contract so block count is deterministically 1.
        let contract_csv = "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
                            1,ul_standard,40,M,NS,250000,6000,2026-01-01\n";
        let contract_file = tempfile::NamedTempFile::with_suffix(".csv").unwrap();
        std::fs::write(contract_file.path(), contract_csv).unwrap();

        let base_cfg = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": contract_file.path().to_str().unwrap(),
            "projection_months": 12,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        });
        let mut scaled_cfg = base_cfg.clone();
        scaled_cfg["lapse_scale"] = serde_json::json!(2.0);

        let base = run_sweep(&base_cfg);
        let scaled = run_sweep(&scaled_cfg);

        // 1 block × (month 0 inception + 12 projected months) = 13 BlockMonthResult events
        // (scenario 0 ONLY, NOT 3 × 13 = 39).
        assert_eq!(
            base.bmr_events.len(),
            13,
            "expected scenario-0-only BlockMonthResult count (13), got {}",
            base.bmr_events.len()
        );
        assert_eq!(
            base.complete_count, 1,
            "projection_complete must fire once across all 3 scenarios"
        );
        assert_eq!(base.scenarios_json["num_scenarios"].as_u64(), Some(3));

        // Composable company expenses must flow through alm_setup on run-scenarios.
        let total_maint_exp: f64 = base
            .bmr_events
            .iter()
            .filter_map(|v| v.get("maintenance_expense").and_then(|x| x.as_f64()))
            .sum();
        assert!(
            total_maint_exp > 0.0,
            "expected positive composable maintenance_expense on run-scenarios, got {total_maint_exp}"
        );

        let surr_sum = |ev: &[serde_json::Value]| -> f64 {
            ev.iter()
                .filter_map(|v| v.get("surrender_benefits_paid").and_then(|x| x.as_f64()))
                .sum()
        };
        let base_surr = surr_sum(&base.bmr_events);
        let scaled_surr = surr_sum(&scaled.bmr_events);
        assert!(base_surr > 0.0, "baseline surrenders must be > 0");
        assert!(
            scaled_surr > base_surr * 1.5,
            "lapse_scale=2.0 must increase run-scenarios surrenders: base={base_surr}, scaled={scaled_surr}"
        );

        // Reduced scenario summaries must also reflect lower ending AV under 2x lapse across all 3 scenarios.
        for idx in 0..3usize {
            let av_base = base.scenarios_json["scenarios"][idx]["final_total_account_value"]
                .as_f64()
                .unwrap();
            let av_scaled = scaled.scenarios_json["scenarios"][idx]["final_total_account_value"]
                .as_f64()
                .unwrap();
            assert!(
                av_scaled < av_base,
                "scenario {idx}: lapse_scale=2.0 should lower ending AV ({av_scaled} vs {av_base})"
            );
        }
    }

    /// ENG-3 (#301): `run-scenarios` resolves multiple products per run and matches
    /// the sum of independent single-product `run-scenarios` runs per scenario.
    #[test]
    fn engine_run_scenarios_multi_product_parity() {
        fn run_for_contracts(
            csv_body: &str,
            products: serde_json::Value,
        ) -> (usize, serde_json::Value) {
            let contract_file = tempfile::NamedTempFile::with_suffix(".csv").unwrap();
            std::fs::write(contract_file.path(), csv_body).unwrap();

            let cfg = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": contract_file.path().to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "premium_factor": 0.01,
                "products": products
            });
            let config_file = write_temp_config(&cfg);
            let data_dir = common::synthetic_data_dir();
            let output_dir = tempfile::tempdir().unwrap();

            let output = Command::new(engine_binary())
                .args([
                    "run-scenarios",
                    "--config",
                    config_file.path().to_str().unwrap(),
                    "--scenario-dir",
                    "scenarios/airg-sample",
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    output_dir.path().to_str().unwrap(),
                    "--max-scenarios",
                    "2",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("Failed to run rips-engine run-scenarios");

            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "run-scenarios failed: {}\n{stdout}",
                String::from_utf8_lossy(&output.stderr)
            );

            let events: Vec<serde_json::Value> = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .collect();
            let bmr_count = events
                .iter()
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("block_month_result"))
                .count();
            let completed_ev = events
                .iter()
                .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("run_completed"))
                .unwrap();
            let scenarios_json: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(completed_ev["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap();
            (bmr_count, scenarios_json)
        }

        let header = "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n";
        let row_ul = "1,ul_standard,35,M,NS,200000,3600,2026-01-01\n";
        let row_gul = "2,gul_lifetime,45,F,NS,300000,4800,2026-01-01\n";

        let (_, ul_only) = run_for_contracts(
            &format!("{header}{row_ul}"),
            serde_json::json!(["ul_standard"]),
        );
        let (_, gul_only) = run_for_contracts(
            &format!("{header}{row_gul}"),
            serde_json::json!(["gul_lifetime"]),
        );
        // Empty `products` array also exercises contract-driven multi-product discovery.
        let (both_bmr, both) =
            run_for_contracts(&format!("{header}{row_ul}{row_gul}"), serde_json::json!([]));

        // 2 blocks × (month 0 inception + 6 projected months) × scenario 0 ONLY = 14 BlockMonthResult events.
        assert_eq!(both_bmr, 14);

        for s in 0..2usize {
            assert_eq!(both["scenarios"][s]["blocks_processed"].as_u64(), Some(2));
            assert_eq!(both["scenarios"][s]["final_policy_count"].as_u64(), Some(2));

            let av_sum = ul_only["scenarios"][s]["final_total_account_value"]
                .as_f64()
                .unwrap()
                + gul_only["scenarios"][s]["final_total_account_value"]
                    .as_f64()
                    .unwrap();
            let av_both = both["scenarios"][s]["final_total_account_value"]
                .as_f64()
                .unwrap();
            assert!(
                (av_both - av_sum).abs() < 1e-6,
                "scenario {s} multi-product AV mismatch: both={av_both}, sum={av_sum}"
            );

            let cf_sum = ul_only["scenarios"][s]["total_net_cash_flow"]
                .as_f64()
                .unwrap()
                + gul_only["scenarios"][s]["total_net_cash_flow"]
                    .as_f64()
                    .unwrap();
            let cf_both = both["scenarios"][s]["total_net_cash_flow"]
                .as_f64()
                .unwrap();
            assert!(
                (cf_both - cf_sum).abs() < 1e-6,
                "scenario {s} multi-product net CF mismatch: both={cf_both}, sum={cf_sum}"
            );
        }
    }

    #[test]
    fn serve_jobs_caches_tables_across_consecutive_runs() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};

        let root = common::synthetic_run_root();
        let config_path = root.join("data/configs/ul_loans_block.json");
        let data_dir = root.join("data");
        if !config_path.exists() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut child = Command::new(env!("CARGO_BIN_EXE_rips-engine"))
            .arg("serve-jobs")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rips-engine serve-jobs");

        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);

        // Expect worker_ready handshake first.
        let mut ready_line = String::new();
        reader
            .read_line(&mut ready_line)
            .expect("read worker_ready");
        let ready: serde_json::Value = serde_json::from_str(ready_line.trim()).unwrap();
        assert_eq!(ready["type"], "worker_ready");

        let mut run_one = |job_id: &str| -> (serde_json::Value, serde_json::Value) {
            let req = serde_json::json!({
                "command": "run",
                "config": config_path,
                "data_dir": data_dir,
                "output_dir": tmp.path(),
                "job_id": job_id,
                "dry_run": true,
            });
            writeln!(stdin, "{}", req).expect("write job request");
            stdin.flush().expect("flush job request");

            let mut completed: Option<serde_json::Value> = None;
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).expect("read stdout event");
                assert!(n > 0, "unexpected EOF before job_done");
                let ev: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                match ev["type"].as_str() {
                    Some("run_completed") => completed = Some(ev),
                    Some("job_done") => return (completed.expect("run_completed"), ev),
                    _ => {}
                }
            }
        };

        let (comp1, done1) = run_one("serve-jobs-test-1");
        assert_eq!(done1["job_id"], "serve-jobs-test-1");
        assert_eq!(done1["exit_code"], 0);
        assert_eq!(done1["cache_hit"], false);
        assert_eq!(comp1["status"], "completed");

        let (comp2, done2) = run_one("serve-jobs-test-2");
        assert_eq!(done2["job_id"], "serve-jobs-test-2");
        assert_eq!(done2["exit_code"], 0);
        assert_eq!(done2["cache_hit"], true);
        assert_eq!(comp2["status"], "completed");
        assert_eq!(comp2["total_policies"], comp1["total_policies"]);

        drop(stdin);
        let status = child.wait().expect("wait serve-jobs");
        assert!(status.success(), "serve-jobs exited with {status}");
    }

    /// Phase 2 (`spec/va-nested-stochastic`): end-to-end monthly nested
    /// stochastic VA AG 43 / VM-21 reserves through both `rips-engine run`
    /// and multi-outer `rips-engine run-scenarios` (outer real-world AIRG
    /// equity/rates × inner risk-neutral CIR/equity scenarios).
    #[test]
    fn va_nested_stochastic_single_outer_and_multi_outer_scenarios() {
        let bin = env!("CARGO_BIN_EXE_rips-engine");
        let root = common::synthetic_run_root();
        let data_dir = root.join("data");
        let tmp = tempfile::tempdir().expect("tempdir");

        // Build a compact 6-policy multi-product VA subset (DBRP, WBRP, DBWB)
        // from the clean-room synthetic sample CSVs so CI stays fast.
        let src_pols =
            std::fs::read_to_string(data_dir.join("inforce/va_benchmark_all19_policies.csv"))
                .unwrap();
        let mut pol_lines = src_pols.lines();
        let pol_hdr = pol_lines.next().unwrap();
        let wanted_prods = ["VAMC_DBRP", "VAMC_WBRP", "VAMC_DBWB"];
        let mut picked_ids = std::collections::HashSet::new();
        let mut selected_pol_rows = vec![pol_hdr.to_string()];
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for line in pol_lines {
            let cols: Vec<&str> = line.split(',').collect();
            if cols.len() >= 2 && wanted_prods.contains(&cols[1]) {
                let prod = cols[1];
                let c = counts.entry(prod).or_insert(0);
                if *c < 2 {
                    *c += 1;
                    picked_ids.insert(cols[0].to_string());
                    selected_pol_rows.push(line.to_string());
                }
            }
            if picked_ids.len() >= 6 {
                break;
            }
        }
        assert_eq!(
            picked_ids.len(),
            6,
            "expected 6 VA benchmark policies across 3 products"
        );
        let pol_path = tmp.path().join("va_mini_policies.csv");
        std::fs::write(&pol_path, selected_pol_rows.join("\n") + "\n").unwrap();

        let src_bkt =
            std::fs::read_to_string(data_dir.join("inforce/va_benchmark_all19_buckets.csv"))
                .unwrap();
        let mut bkt_lines = src_bkt.lines();
        let bkt_hdr = bkt_lines.next().unwrap();
        let mut selected_bkt_rows = vec![bkt_hdr.to_string()];
        for line in bkt_lines {
            if let Some(pid) = line.split(',').next()
                && picked_ids.contains(pid)
            {
                selected_bkt_rows.push(line.to_string());
            }
        }
        let bkt_path = tmp.path().join("va_mini_buckets.csv");
        std::fs::write(&bkt_path, selected_bkt_rows.join("\n") + "\n").unwrap();

        let cfg = serde_json::json!({
            "run_name": "va-nested-phase2-e2e",
            "owner": "test",
            "projection_date": "2014-06-01",
            "products": ["VAMC_DBRP", "VAMC_WBRP", "VAMC_DBWB"],
            "contract_file": pol_path,
            "buckets_file": bkt_path,
            "projection_months": 6,
            "asset_model": "simple",
            "parallel": false,
            "premium_factor": 0.0,
            "product_mappings": "../config/product_mappings.toml",
            "use_gpu": false,
            "inner_loop": {
                "frequency": "monthly",
                "bases": ["ag43_cte70"],
                "stochastic": {
                    "scenario_template_file": "scenarios/va_rn_benchmark.toml",
                    "num_scenarios": 8,
                    "cte_level": 0.70,
                    "seed": 42
                }
            }
        });
        let cfg_path = tmp.path().join("va_nested_cfg.json");
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

        // 1. Single-outer `rips-engine run --dry-run`
        let run_out_dir = tmp.path().join("single_out");
        let run_out = Command::new(bin)
            .env("RUST_LOG", "insurance_core::alm::va_inner_loop=info")
            .args([
                "run",
                "--config",
                cfg_path.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                run_out_dir.to_str().unwrap(),
                "--dry-run",
            ])
            .output()
            .expect("spawn rips-engine run");
        let run_stdout = String::from_utf8_lossy(&run_out.stdout);
        let run_stderr = String::from_utf8_lossy(&run_out.stderr);
        assert!(
            run_out.status.success(),
            "rips-engine run failed:\nSTDOUT:\n{run_stdout}\nSTDERR:\n{run_stderr}"
        );
        let completed = run_stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_completed")
            .expect("run_completed event on rips-engine run");
        assert_eq!(completed["status"], "completed");
        assert_assurance_timing(&completed, true);
        assert!(
            run_stderr.contains("VA AG 43 / VM-21 stochastic reserves computed"),
            "expected VA AG 43 / VM-21 stochastic kernel firing in stderr:\n{run_stderr}"
        );

        // 2. Multi-outer `rips-engine run-scenarios` against `va-rw-sample`
        let scen_out_dir = tmp.path().join("scen_out");
        let scen_out = Command::new(bin)
            .args([
                "run-scenarios",
                "--config",
                cfg_path.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/va-rw-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                scen_out_dir.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("spawn rips-engine run-scenarios");
        let scen_stdout = String::from_utf8_lossy(&scen_out.stdout);
        let scen_stderr = String::from_utf8_lossy(&scen_out.stderr);
        assert!(
            scen_out.status.success(),
            "rips-engine run-scenarios failed:\nSTDOUT:\n{scen_stdout}\nSTDERR:\n{scen_stderr}"
        );
        let scen_completed = scen_stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_completed")
            .expect("run_completed event on run-scenarios");
        assert_eq!(scen_completed["status"], "completed");
        assert_assurance_timing(&scen_completed, true);
        let acc_retained = scen_completed["assurance_timing"]["families"]["accounting"]["retained"]
            .as_array()
            .expect("accounting retained array");
        for unit in ["journal_lines", "account_period_roll_forwards"] {
            let count = acc_retained
                .iter()
                .find(|entry| entry["unit"] == unit)
                .and_then(|entry| entry["count"].as_u64())
                .unwrap_or_else(|| {
                    panic!("missing accounting retained unit {unit}: {acc_retained:?}")
                });
            assert!(count > 0, "expected {unit} > 0, got {count}");
        }
        let scen_run_id = scen_stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_started")
            .and_then(|v| v["run_id"].as_str().map(String::from))
            .expect("run_started event on run-scenarios");
        let scen_json_path = scen_out_dir
            .join("runs")
            .join(format!("{scen_run_id}_scenarios.json"));
        let scen_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&scen_json_path).unwrap()).unwrap();
        let scens = scen_json["scenarios"].as_array().expect("scenarios array");
        assert_eq!(scens.len(), 2, "expected 2 outer scenarios");

        let r0 = scens[0]["final_reserves"]["ag43_cte70"]
            .as_f64()
            .expect("scenario 0 final ag43_cte70");
        let r1 = scens[1]["final_reserves"]["ag43_cte70"]
            .as_f64()
            .expect("scenario 1 final ag43_cte70");
        assert!(
            r0 > 0.0 && r1 > 0.0,
            "expected positive final reserves: r0={r0}, r1={r1}"
        );
        assert!(
            (r0 - r1).abs() > 1.0,
            "distinct outer RW scenarios must yield distinct nested AG43 reserves: r0={r0}, r1={r1}"
        );
        for (i, sc) in scens.iter().enumerate() {
            let prof = sc["reserve_profile"]["ag43_cte70"]
                .as_array()
                .unwrap_or_else(|| panic!("missing reserve_profile on scenario {i}"));
            assert_eq!(
                prof.len(),
                7,
                "scenario {i} reserve_profile must have 7 months (0..=6)"
            );
            for v in prof {
                assert!(v.as_f64().unwrap() > 0.0);
            }
        }

        // F3: Verify the written RunManifest records explicit `cte_aggregation_grouping`.
        let manifest_path = scen_out_dir
            .join("runs")
            .join(format!("{scen_run_id}.json"));
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert_eq!(
            manifest["cte_aggregation_grouping"].as_str(),
            Some("block"),
            "manifest must record configured cte_aggregation_grouping"
        );
        assert_eq!(
            manifest["reconciliation_mode"].as_str(),
            Some("inline_invariants"),
            "omitted reconciliation_mode must default to inline_invariants"
        );
        assert_eq!(
            manifest["family_reconciliation_modes"]["reserve_coverage"]["effective"].as_str(),
            Some("inline_invariants"),
            "reserve_coverage must execute inline_invariants (#782a)"
        );
        assert!(
            manifest["family_reconciliation_modes"]["reserve_coverage"]
                .get("inline_unavailable")
                .and_then(|v| v.as_bool())
                != Some(true),
            "reserve_coverage must no longer disclose inline_unavailable (#782a)"
        );
        assert_eq!(
            manifest["family_reconciliation_modes"]["population"]["effective"].as_str(),
            Some("inline_invariants"),
            "population must execute inline_invariants (#790)"
        );
        assert_ne!(
            manifest["family_reconciliation_modes"]["population"]
                .get("inline_unavailable")
                .and_then(|v| v.as_bool()),
            Some(true),
            "population must no longer disclose inline_unavailable (#790)"
        );
        assert_eq!(
            manifest["family_reconciliation_modes"]["contract_value"]["effective"].as_str(),
            Some("inline_invariants"),
            "contract_value must execute inline_invariants (#791)"
        );
        assert_ne!(
            manifest["family_reconciliation_modes"]["contract_value"]
                .get("inline_unavailable")
                .and_then(|v| v.as_bool()),
            Some(true),
            "contract_value must no longer disclose inline_unavailable (#791)"
        );
        assert!(
            manifest["family_reconciliation_modes"]
                .get("reinsurance")
                .is_none(),
            "unceded VA test should omit reinsurance mode"
        );
        let completed_ev = scen_stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_completed")
            .expect("run_completed event on run-scenarios");
        assert_eq!(
            completed_ev["reconciliation_mode"],
            manifest["reconciliation_mode"]
        );
        assert_eq!(
            completed_ev["family_reconciliation_modes"],
            manifest["family_reconciliation_modes"]
        );

        // E13: Shorten the inner scenario horizon to 6 months (shorter than the
        // 7m/22m remaining maturities of the picked policies) so obligations
        // truncate and verify `RunManifest.degradation_counts` is populated
        // with `ProjectionTruncated > 0` end-to-end.
        let short_tpl = std::fs::read_to_string(data_dir.join("scenarios/va_rn_benchmark.toml"))
            .unwrap()
            .replace("projection_months = 720", "projection_months = 6")
            .replace("projection_months = 360", "projection_months = 6");
        let short_tpl_path = tmp.path().join("va_rn_short.toml");
        std::fs::write(&short_tpl_path, short_tpl).unwrap();
        let mut trunc_cfg = cfg.clone();
        trunc_cfg["projection_months"] = serde_json::json!(1);
        trunc_cfg["inner_loop"]["stochastic"]["scenario_template_file"] =
            serde_json::json!(short_tpl_path.to_str().unwrap());
        let trunc_cfg_path = tmp.path().join("va_trunc_cfg.json");
        std::fs::write(
            &trunc_cfg_path,
            serde_json::to_string_pretty(&trunc_cfg).unwrap(),
        )
        .unwrap();
        let trunc_out_dir = tmp.path().join("trunc_out");
        let trunc_out = Command::new(bin)
            .args([
                "run-scenarios",
                "--config",
                trunc_cfg_path.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/va-rw-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                trunc_out_dir.to_str().unwrap(),
                "--max-scenarios",
                "1",
            ])
            .output()
            .expect("spawn truncated rips-engine run-scenarios");
        assert!(
            trunc_out.status.success(),
            "truncated run-scenarios failed: {}",
            String::from_utf8_lossy(&trunc_out.stderr)
        );
        let trunc_run_id = String::from_utf8_lossy(&trunc_out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_started")
            .and_then(|v| v["run_id"].as_str().map(String::from))
            .expect("run_started event on truncated run-scenarios");
        let trunc_manifest_path = trunc_out_dir
            .join("runs")
            .join(format!("{trunc_run_id}.json"));
        let trunc_manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&trunc_manifest_path).unwrap()).unwrap();
        let degradations = trunc_manifest["degradation_counts"]
            .as_object()
            .expect("truncated VA run must populate manifest.degradation_counts (E13)");
        assert!(
            degradations
                .get("ProjectionTruncated")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                > 0,
            "expected ProjectionTruncated > 0 in degradation_counts, got: {degradations:?}"
        );
    }

    /// Issue #444: opt-in optimal-transport `model_risk` sensitivity curves and
    /// baseline scenario-distribution drift in `rips-engine run-scenarios`.
    /// Verifies zero impact when `model_risk` is absent, exact monotone W1
    /// robust CTE / VaR curves when configured, W1 = W2 = 0 self-drift, and
    /// positive W1/W2 drift under a lapse stress.
    #[test]
    fn engine_run_scenarios_optimal_transport_model_risk_and_drift() {
        let data_dir = common::synthetic_data_dir();
        let bin = engine_binary();
        let tmp = tempfile::tempdir().expect("tempdir");

        let run_case =
            |label: &str, cfg: &serde_json::Value| -> (std::path::PathBuf, serde_json::Value) {
                let cfg_path = tmp.path().join(format!("{label}_cfg.json"));
                std::fs::write(&cfg_path, serde_json::to_string_pretty(cfg).unwrap()).unwrap();
                let out_dir = tmp.path().join(format!("{label}_out"));
                let out = Command::new(&bin)
                    .args([
                        "run-scenarios",
                        "--config",
                        cfg_path.to_str().unwrap(),
                        "--scenario-dir",
                        "scenarios/va-rw-sample",
                        "--data-dir",
                        data_dir.to_str().unwrap(),
                        "--output-dir",
                        out_dir.to_str().unwrap(),
                        "--max-scenarios",
                        "4",
                    ])
                    .output()
                    .expect("spawn rips-engine run-scenarios");
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    out.status.success(),
                    "{label} failed:\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
                );
                let run_id = stdout
                    .lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .find(|v| v["type"] == "run_started")
                    .and_then(|v| v["run_id"].as_str().map(String::from))
                    .expect("run_started event");
                let json_path = out_dir
                    .join("runs")
                    .join(format!("{run_id}_scenarios.json"));
                let parsed: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
                (json_path, parsed)
            };

        // 1. Baseline run WITHOUT `model_risk`: must omit `model_risk` cleanly.
        let contract_csv = "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
                            1,ul_standard,40,M,NS,250000,6000,2026-01-01\n";
        let contract_path = tmp.path().join("ot_contract.csv");
        std::fs::write(&contract_path, contract_csv).unwrap();
        let base_cfg = serde_json::json!({
            "projection_date": "2026-01-01",
            "products": ["ul_standard"],
            "contract_file": contract_path.to_str().unwrap(),
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false
        });
        let (base_path, base_json) = run_case("baseline", &base_cfg);
        assert!(
            base_json.get("model_risk").is_none(),
            "unconfigured run-scenarios must omit model_risk"
        );

        // 2. Identical run WITH `model_risk` pointing at `base_path`: W1 = W2 = 0 drift,
        //    exact closed-form robust CTE add-ons, and robust VaR <= robust CTE.
        let mut self_cfg = base_cfg.clone();
        self_cfg["model_risk"] = serde_json::json!({
            "cte_level": 0.70,
            "order": "w1",
            "epsilons": [0.0, 500.0, 2000.0],
            "baseline_scenarios_file": base_path.to_str().unwrap()
        });
        let (_, self_json) = run_case("self_check", &self_cfg);
        let mr = &self_json["model_risk"];
        assert!(
            mr.is_object(),
            "expected model_risk object in scenarios JSON"
        );
        let av_mr = &mr["metrics"]["final_total_account_value"];
        let cte_curve = av_mr["robust_cte_curve"].as_array().unwrap();
        let var_curve = av_mr["robust_var_curve"].as_array().unwrap();
        assert_eq!(cte_curve.len(), 3);
        assert_eq!(var_curve.len(), 3);
        for (c, v) in cte_curve.iter().zip(var_curve) {
            let eps = c["epsilon"].as_f64().unwrap();
            let addon = c["model_risk_addon"].as_f64().unwrap();
            assert!((addon - eps / 0.30).abs() < 1e-6);
            assert!(
                v["robust_value"].as_f64().unwrap() <= c["robust_value"].as_f64().unwrap() + 1e-6
            );
        }
        assert!(
            cte_curve[2]["robust_value"].as_f64().unwrap()
                > cte_curve[0]["robust_value"].as_f64().unwrap()
        );
        let self_drift = &mr["baseline_drift"]["final_total_account_value"];
        assert!(self_drift["w1"].as_f64().unwrap().abs() < 1e-9);
        assert!(self_drift["w2"].as_f64().unwrap().abs() < 1e-9);

        // 3. Lapse-stressed run against baseline: strictly positive W1 and W2 >= W1.
        let mut stress_cfg = self_cfg.clone();
        stress_cfg["lapse_scale"] = serde_json::json!(2.5);
        let (_, stress_json) = run_case("lapse_stress", &stress_cfg);
        let stress_drift =
            &stress_json["model_risk"]["baseline_drift"]["final_total_account_value"];
        let w1 = stress_drift["w1"].as_f64().unwrap();
        let w2 = stress_drift["w2"].as_f64().unwrap();
        assert!(
            w1 > 0.0,
            "expected positive W1 drift under lapse stress, got {w1}"
        );
        assert!(w2 + 1e-9 >= w1, "W2 ({w2}) must be >= W1 ({w1})");
    }

    /// End-to-end `rips-engine run-scenarios` economic hedge-effectiveness test
    /// (`spec/va-dynamic-hedging` T-303, REQ-203, REQ-501..503, REQ-604):
    /// 1. Deterministic `run --dry-run` with `target_delta_ratio > 0` fails loudly
    ///    because deterministic outer scenarios have no `equity_return` (REQ-203).
    /// 2. Multi-scenario `run-scenarios` on `VA_GROWTH` policies under `va-rw-sample`
    ///    emits `hedge_effectiveness` in `{run_id}_scenarios.json` and
    ///    `dynamic_hedging` provenance in `{run_id}.json`, with zero `"vm21"`/`"VM-21"`
    ///    field names, tail guarantee cost & surplus shortfall compression, strictly
    ///    positive reconciled transaction/roll costs and basis-risk residuals, and
    ///    monotonic error-factor-adjusted costs for `E = 0.0, 0.05, 1.0`.
    #[test]
    fn va_dynamic_hedging_run_scenarios_e2e_economic_effectiveness() {
        use actuarial_math::hedging::{
            HedgeEffectivenessReport, HedgeGreekTarget, ScenarioHedgeOutcome,
        };

        let bin = env!("CARGO_BIN_EXE_rips-engine");
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();

        // Seasoned ITM VA_GLWB_STRESS contract (issue_age=65, seasoned past surrender
        // charge, $150k benefit base vs $100k AV: 80% Equity / 20% FixedIncome) so
        // the guarantee is genuinely in-the-money and Greeks come from BumpFullEngine
        // (matching the FullEngine reserve model exactly, zero tier mismatch).
        let pol_path = tmp.path().join("va_hedge_pol.csv");
        std::fs::write(
            &pol_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
             9401,VA_GLWB_STRESS,65,M,NS,0,150000,Annual,2020-01-01\n",
        )
        .unwrap();
        let bkt_path = tmp.path().join("va_hedge_bkt.csv");
        std::fs::write(
            &bkt_path,
            "policy_id,bucket_seq,bucket_kind,value,credited_rate_annual,segment_id,deposit_value,deposit_month,term_months,cap,par_rate,floor,index_id,settled,asset_class\n\
             9401,1,SeparateAccount,80000.00,,,,,,,,,,,Equity\n\
             9401,2,SeparateAccount,20000.00,,,,,,,,,,,FixedIncome\n",
        )
        .unwrap();
        let cfg = serde_json::json!({
            "run_name": "va-dynamic-hedging-e2e",
            "owner": "test",
            "projection_date": "2026-01-01",
            "products": ["VA_GLWB_STRESS"],
            "contract_file": pol_path,
            "buckets_file": bkt_path,
            "projection_months": 12,
            "asset_model": "simple",
            "parallel": false,
            "premium_factor": 0.0,
            "product_mappings": "../config/product_mappings.toml",
            "use_gpu": false,
            "inner_loop": {
                "frequency": "monthly",
                "bases": ["best_estimate"],
                "stochastic": {
                    "scenario_template_file": "scenarios/va_rn_benchmark.toml",
                    "num_scenarios": 16,
                    "cte_level": 0.70,
                    "seed": 42,
                    "common_random_numbers": true
                }
            },
            "va_greeks": {
                "enabled": true,
                "delta_mode": "equity_only",
                "rate_rho_mode": "discount_only",
                "full_engine_policy": "simplified_kernel_proxy"
            },
            "dynamic_hedging": {
                "enabled": true,
                "greek_target": "cte70",
                "error_factor_e": 0.05,
                "target_basis": "best_estimate",
                "target_delta_ratio": 1.0,
                "target_rho_ratio": 1.0,
                "delta_source": "primary_equity_only",
                "rebalance_frequency": "monthly",
                "swap_tenor_months": 120,
                "futures_transaction_cost_bps": 1.0,
                "futures_roll_cost_bps": 0.5,
                "swap_transaction_cost_bps": 2.0,
                "swap_roll_cost_bps": 0.5,
                "include_inception_cost": true
            }
        });
        let cfg_path = tmp.path().join("va_hedge_cfg.json");
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

        // 1. REQ-203: deterministic `run --dry-run` lacks outer `equity_return` and
        //    must fail loudly before running when `target_delta_ratio > 0`.
        let det_out = Command::new(bin)
            .args([
                "run",
                "--config",
                cfg_path.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                tmp.path().join("det_out").to_str().unwrap(),
                "--dry-run",
            ])
            .output()
            .expect("spawn rips-engine run");
        assert!(
            !det_out.status.success(),
            "deterministic run without outer equity_return must fail when target_delta_ratio > 0"
        );
        let det_combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&det_out.stdout),
            String::from_utf8_lossy(&det_out.stderr)
        );
        assert!(
            det_combined.contains("equity_return"),
            "expected REQ-203 equity_return validation error, got:\n{det_combined}"
        );

        // 2. Multi-scenario `run-scenarios` on `va-rw-sample` (10 scenarios, 12 months).
        let scen_out_dir = tmp.path().join("scen_out");
        let scen_out = Command::new(bin)
            .args([
                "run-scenarios",
                "--config",
                cfg_path.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/va-rw-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                scen_out_dir.to_str().unwrap(),
                "--max-scenarios",
                "10",
            ])
            .output()
            .expect("spawn rips-engine run-scenarios");
        let scen_stdout = String::from_utf8_lossy(&scen_out.stdout);
        let scen_stderr = String::from_utf8_lossy(&scen_out.stderr);
        assert!(
            scen_out.status.success(),
            "rips-engine run-scenarios failed:\nSTDOUT:\n{scen_stdout}\nSTDERR:\n{scen_stderr}"
        );

        let run_id = scen_stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_started")
            .and_then(|v| v["run_id"].as_str().map(String::from))
            .expect("run_started event");

        // 3. Inspect `{run_id}_scenarios.json` economic hedge-effectiveness report.
        let scen_json_raw = std::fs::read_to_string(
            scen_out_dir
                .join("runs")
                .join(format!("{run_id}_scenarios.json")),
        )
        .unwrap();
        assert!(
            !scen_json_raw.to_ascii_lowercase().contains("vm21")
                && !scen_json_raw.to_ascii_lowercase().contains("vm-21"),
            "REQ-503 naming invariant: no VM-21 labels in scenarios JSON"
        );
        let scen_json: serde_json::Value = serde_json::from_str(&scen_json_raw).unwrap();
        let report: HedgeEffectivenessReport =
            serde_json::from_value(scen_json["hedge_effectiveness"].clone())
                .expect("hedge_effectiveness report must deserialize");
        assert_eq!(report.num_scenarios, 10);
        assert_eq!(report.greek_target, HedgeGreekTarget::Cte70);
        assert_eq!(report.target_basis, "best_estimate");
        assert!((report.error_factor_e - 0.05).abs() < 1e-12);

        // REQ-604(a): tail guarantee cost & surplus shortfall compress materially vs unhedged.
        assert!(
            report.hedged_guarantee_cost.cte70 < report.unhedged_guarantee_cost.cte70,
            "expected hedged CTE70 cost ({:.2}) < unhedged ({:.2})",
            report.hedged_guarantee_cost.cte70,
            report.unhedged_guarantee_cost.cte70
        );
        assert!(
            report.hedged_guarantee_cost.cte95 < report.unhedged_guarantee_cost.cte95,
            "expected hedged CTE95 cost ({:.2}) < unhedged ({:.2})",
            report.hedged_guarantee_cost.cte95,
            report.unhedged_guarantee_cost.cte95
        );
        assert!(
            report.hedge_effectiveness_ratio_cte70 > 0.0,
            "expected positive CTE70 effectiveness ratio, got {}",
            report.hedge_effectiveness_ratio_cte70
        );
        assert!(
            report.hedged_surplus_change.cte70_shortfall
                < report.unhedged_surplus_change.cte70_shortfall,
            "expected hedged CTE70 surplus shortfall ({:.2}) < unhedged ({:.2})",
            report.hedged_surplus_change.cte70_shortfall,
            report.unhedged_surplus_change.cte70_shortfall
        );

        // REQ-604(b)/(c): friction costs & basis risk strictly positive and reconciled with rows.
        assert!(report.mean_total_transaction_costs > 0.0);
        assert!(report.mean_total_roll_costs > 0.0);
        assert!(report.mean_abs_basis_risk_residual > 0.0);
        let outcomes: Vec<ScenarioHedgeOutcome> = scen_json["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                serde_json::from_value(row["hedge_outcome"].clone())
                    .expect("each scenario row must carry hedge_outcome")
            })
            .collect();
        assert_eq!(outcomes.len(), 10);
        let mean_tc = outcomes
            .iter()
            .map(|o| o.total_transaction_costs)
            .sum::<f64>()
            / 10.0;
        let mean_rc = outcomes.iter().map(|o| o.total_roll_costs).sum::<f64>() / 10.0;
        assert!((mean_tc - report.mean_total_transaction_costs).abs() < 1e-6);
        assert!((mean_rc - report.mean_total_roll_costs).abs() < 1e-6);

        // REQ-604(d): error-factor monotonicity for E = 0.0, 0.05, 1.0.
        let r_e0 = HedgeEffectivenessReport::from_outcomes(
            HedgeGreekTarget::Cte70,
            "best_estimate",
            0.0,
            &outcomes,
        );
        let r_e05 = HedgeEffectivenessReport::from_outcomes(
            HedgeGreekTarget::Cte70,
            "best_estimate",
            0.05,
            &outcomes,
        );
        let r_e1 = HedgeEffectivenessReport::from_outcomes(
            HedgeGreekTarget::Cte70,
            "best_estimate",
            1.0,
            &outcomes,
        );
        assert!(
            (r_e0.error_factor_adjusted_cost.cte70 - report.hedged_guarantee_cost.cte70).abs()
                < 1e-9
        );
        assert!(
            (r_e05.error_factor_adjusted_cost.cte70 - report.error_factor_adjusted_cost.cte70)
                .abs()
                < 1e-9
        );
        assert!(
            (r_e1.error_factor_adjusted_cost.cte70 - report.unhedged_guarantee_cost.cte70).abs()
                < 1e-9
        );
        assert!(
            r_e0.error_factor_adjusted_cost.cte70 < r_e05.error_factor_adjusted_cost.cte70
                && r_e05.error_factor_adjusted_cost.cte70 < r_e1.error_factor_adjusted_cost.cte70
        );

        // 4. Inspect `{run_id}.json` RunManifest dynamic_hedging provenance (REQ-502).
        let manifest_raw =
            std::fs::read_to_string(scen_out_dir.join("runs").join(format!("{run_id}.json")))
                .unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
        let dh = &manifest["dynamic_hedging"];
        assert!(
            dh.is_object(),
            "manifest must record dynamic_hedging provenance"
        );
        let dh_str = serde_json::to_string(dh).unwrap().to_ascii_lowercase();
        assert!(!dh_str.contains("vm21") && !dh_str.contains("vm-21"));
        assert_eq!(dh["greek_target"].as_str(), Some("cte70"));
        assert_eq!(dh["target_basis"].as_str(), Some("best_estimate"));
        assert_eq!(dh["delta_mode"].as_str(), Some("equity_only"));
        assert_eq!(dh["rate_rho_mode"].as_str(), Some("discount_only"));
        assert!((dh["error_factor_e"].as_f64().unwrap() - 0.05).abs() < 1e-12);
        assert!(
            dh.get("blocks").is_none(),
            "multi-scenario manifest must use multi_scenario_blocks instead of single-scenario blocks"
        );
        let blocks = dh["multi_scenario_blocks"]
            .as_object()
            .expect("multi-scenario block hedge summaries");
        assert!(
            !blocks.is_empty(),
            "expected non-empty per-block multi-scenario hedge summaries"
        );
        let total_rebal: u64 = blocks
            .values()
            .map(|b| b["execution_totals"]["rebalanced_months"].as_u64().unwrap())
            .sum();
        let total_skip: u64 = blocks
            .values()
            .map(|b| {
                b["execution_totals"]["skipped_rebalance_months"]
                    .as_u64()
                    .unwrap()
            })
            .sum();
        let expected_tx_sum: f64 = blocks
            .values()
            .map(|b| b["expected"]["transaction_costs"].as_f64().unwrap())
            .sum();
        for b in blocks.values() {
            assert_eq!(
                b["execution_totals"]["scenarios_executed"].as_u64(),
                Some(10)
            );
            assert_eq!(
                b["scenario_weighting"]["scheme"].as_str(),
                Some("equal_weight")
            );
            assert_eq!(b["scenario_weighting"]["scenario_count"].as_u64(), Some(10));
        }
        assert!(
            (expected_tx_sum - report.mean_total_transaction_costs).abs() < 1e-6,
            "manifest expected.transaction_costs ({expected_tx_sum}) must reconcile 1-to-1 with HedgeEffectivenessReport.mean_total_transaction_costs ({})",
            report.mean_total_transaction_costs
        );
        assert_eq!(
            total_skip, 0,
            "expected zero skipped rebalances on monthly VA Greeks"
        );
        assert!(
            total_rebal >= 10 * 13,
            "expected 13 rebalances (m0..m12) × 10 scenarios, got {total_rebal}"
        );
    }

    // ── Reinsurance ALM Engine Wiring E2E (#447, T-303) ──────────────────────

    fn extract_run_id_from_stdout(stdout: &str) -> String {
        stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_started")
            .and_then(|v| v["run_id"].as_str().map(String::from))
            .expect("run_started event must contain run_id")
    }

    #[test]
    fn reinsurance_ul_coinsurance_e2e_manifest_monthly_and_unconfigured_identity() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();

        let base_cfg = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": "contracts/contracts.csv",
            "projection_months": 12,
            "parallel": false,
            "premium_factor": 0.01,
            "products": ["ul_standard"]
        });
        let base_cfg_path = tmp.path().join("base.json");
        std::fs::write(
            &base_cfg_path,
            serde_json::to_string_pretty(&base_cfg).unwrap(),
        )
        .unwrap();

        let run_one = |cfg_path: &Path, out_dir: &Path| {
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("spawn rips-engine run");
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            assert!(
                out.status.success(),
                "rips-engine run failed:\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
            );
            let run_id = extract_run_id_from_stdout(&stdout);
            let manifest: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(out_dir.join("runs").join(format!("{run_id}.json")))
                    .unwrap(),
            )
            .unwrap();
            let monthly: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(
                    out_dir.join("runs").join(format!("{run_id}_monthly.json")),
                )
                .unwrap(),
            )
            .unwrap();
            (manifest, monthly)
        };

        // 1. Unconfigured run omits `reinsurance` from manifest & monthly JSON and is deterministic.
        let (base_manifest_1, base_monthly_1) = run_one(&base_cfg_path, &tmp.path().join("b1"));
        let (base_manifest_2, base_monthly_2) = run_one(&base_cfg_path, &tmp.path().join("b2"));
        assert!(
            base_manifest_1.get("reinsurance").is_none(),
            "unconfigured run must omit RunManifest.reinsurance"
        );
        assert_eq!(
            base_monthly_1, base_monthly_2,
            "unconfigured monthly results must be bit-identical"
        );
        assert_eq!(
            base_manifest_1["blocks_processed"],
            base_manifest_2["blocks_processed"]
        );

        // 2. Coinsured UL run using shipped `data/reinsurance/example.toml`.
        let mut reins_cfg = base_cfg.clone();
        reins_cfg["reinsurance_config"] = serde_json::json!("reinsurance/example.toml");
        let reins_cfg_path = tmp.path().join("reins.json");
        std::fs::write(
            &reins_cfg_path,
            serde_json::to_string_pretty(&reins_cfg).unwrap(),
        )
        .unwrap();
        let (reins_manifest, reins_monthly) = run_one(&reins_cfg_path, &tmp.path().join("r1"));

        let reins = &reins_manifest["reinsurance"];
        assert!(
            reins.is_object(),
            "manifest must record reinsurance provenance"
        );
        assert_eq!(
            reins["config_path"].as_str(),
            Some("reinsurance/example.toml")
        );
        let expected_hash = actuarial_math::common::sha256_hex(
            &std::fs::read(data_dir.join("reinsurance/example.toml")).unwrap(),
        );
        assert_eq!(reins["config_hash"].as_str(), Some(expected_hash.as_str()));
        assert_eq!(reins["yrt_reserve_credit_policy"].as_str(), Some("none_v1"));
        assert_eq!(
            reins["matched_treaties"]["ul_standard"].as_str(),
            Some("COINS_001 (coinsurance)")
        );

        let blocks = reins["blocks"]
            .as_object()
            .expect("reinsurance blocks summary");
        assert!(!blocks.is_empty());
        let sum = blocks.values().next().unwrap();
        let ceded_prem = sum["total_ceded_premium"].as_f64().unwrap();
        let ceding_comm = sum["total_ceding_commission"].as_f64().unwrap();
        let ceded_death = sum["total_ceded_death_claims"].as_f64().unwrap();
        assert!(
            ceded_prem > 0.0,
            "expected positive ceded premium, got {ceded_prem}"
        );
        assert!(
            (ceding_comm - 0.10 * ceded_prem).abs() < 1e-6,
            "expected 10% ceding commission ({}), got {ceding_comm}",
            0.10 * ceded_prem
        );
        assert!(ceded_death > 0.0, "expected positive ceded death claims");
        assert_eq!(sum["active_treaties"], serde_json::json!(["COINS_001"]));
        assert_eq!(sum["active_months"].as_u64(), Some(12));

        // Monthly JSON carries `reinsurance` on months 1..=12 with exact 30% coinsurance.
        let m_blocks = reins_monthly.as_object().expect("monthly JSON object");
        let months = m_blocks.values().next().unwrap().as_array().unwrap();
        assert!(months[1]["reinsurance"].is_object());
        let m1_prem = months[1]["cash_flows"]["premiums_received"]
            .as_f64()
            .unwrap();
        let m1_ceded = months[1]["reinsurance"]["by_treaty"]["COINS_001"]["flows"]["ceded_premium"]
            .as_f64()
            .unwrap();
        assert!(
            (m1_ceded - 0.30 * m1_prem).abs() < 1e-6,
            "expected 30% ceded premium ({}), got {m1_ceded}",
            0.30 * m1_prem
        );
    }

    #[test]
    fn reinsurance_term_yrt_excess_of_retention_e2e() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();

        // Two TERM_20 policies: $80k (below $100k retention -> $0 ceded) + $250k ($150k excess).
        let csv_path = tmp.path().join("term_yrt.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             1,TERM_20,40,M,NS,80000,600,2026-01-01\n\
             2,TERM_20,40,M,NS,250000,1800,2026-01-01\n",
        )
        .unwrap();

        let cfg = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_path.to_str().unwrap(),
            "projection_months": 6,
            "parallel": false,
            "products": ["TERM_20"],
            "reinsurance_config": "reinsurance/example.toml"
        });
        let cfg_path = tmp.path().join("term_yrt.json");
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        let out_dir = tmp.path().join("out");

        let out = Command::new(&bin)
            .args([
                "run",
                "--config",
                cfg_path.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--dry-run",
                "--write-monthly-json",
            ])
            .output()
            .expect("spawn rips-engine run");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "TERM_20 YRT run failed:\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        );

        let run_id = extract_run_id_from_stdout(&stdout);
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_dir.join("runs").join(format!("{run_id}.json"))).unwrap(),
        )
        .unwrap();
        let reins = &manifest["reinsurance"];
        assert_eq!(
            reins["matched_treaties"]["TERM_20"].as_str(),
            Some("YRT_001 (yrt)")
        );
        assert_eq!(reins["yrt_reserve_credit_policy"].as_str(), Some("none_v1"));
        let sum = reins["blocks"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap();
        assert_eq!(sum["total_ceded_premium"].as_f64().unwrap(), 0.0);
        assert!(sum["total_yrt_premium"].as_f64().unwrap() > 0.0);
        assert!(sum["total_ceded_death_claims"].as_f64().unwrap() > 0.0);
        assert!(
            sum.get("ending_reserve_credit").is_none(),
            "YRT v1 must book zero reserve credit"
        );
    }

    #[test]
    fn reinsurance_run_scenarios_and_dirsa_emit_summary_and_manifest() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();

        let make_cfg = |with_reins: bool| {
            let mut v = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": "contracts/contracts.csv",
                "projection_months": 6,
                "parallel": false,
                "premium_factor": 0.01,
                "products": ["ul_standard"]
            });
            if with_reins {
                v["reinsurance_config"] = serde_json::json!("reinsurance/example.toml");
            }
            v
        };

        // 1. `run-scenarios` WITHOUT reinsurance omits `reinsurance_summary` and `manifest.reinsurance`.
        let cfg_off = tmp.path().join("scen_off.json");
        std::fs::write(
            &cfg_off,
            serde_json::to_string_pretty(&make_cfg(false)).unwrap(),
        )
        .unwrap();
        let out_off = tmp.path().join("out_off");
        let res_off = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                cfg_off.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/va-rw-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_off.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("spawn run-scenarios off");
        assert!(res_off.status.success());
        let id_off = extract_run_id_from_stdout(&String::from_utf8_lossy(&res_off.stdout));
        let json_off: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                out_off
                    .join("runs")
                    .join(format!("{id_off}_scenarios.json")),
            )
            .unwrap(),
        )
        .unwrap();
        let man_off: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_off.join("runs").join(format!("{id_off}.json"))).unwrap(),
        )
        .unwrap();
        assert!(json_off.get("reinsurance_summary").is_none());
        assert!(
            json_off["scenarios"][0]
                .get("reinsurance_summary")
                .is_none()
        );
        assert!(man_off.get("reinsurance").is_none());

        // 2. `run-scenarios` WITH reinsurance emits per-scenario + merged `reinsurance_summary` & manifest.
        let cfg_on = tmp.path().join("scen_on.json");
        std::fs::write(
            &cfg_on,
            serde_json::to_string_pretty(&make_cfg(true)).unwrap(),
        )
        .unwrap();
        let out_on = tmp.path().join("out_on");
        let res_on = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                cfg_on.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/va-rw-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_on.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("spawn run-scenarios on");
        let stdout_on = String::from_utf8_lossy(&res_on.stdout);
        let stderr_on = String::from_utf8_lossy(&res_on.stderr);
        assert!(
            res_on.status.success(),
            "run-scenarios with reinsurance failed:\nSTDOUT:\n{stdout_on}\nSTDERR:\n{stderr_on}"
        );
        let completed_on = find_run_completed_event(&stdout_on);
        assert_additive_timing(&completed_on);
        assert_eq!(completed_on["timing"]["ledger_write_ms"].as_u64(), Some(0));
        let id_on = extract_run_id_from_stdout(&stdout_on);
        let json_on: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_on.join("runs").join(format!("{id_on}_scenarios.json")))
                .unwrap(),
        )
        .unwrap();
        let man_on: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_on.join("runs").join(format!("{id_on}.json"))).unwrap(),
        )
        .unwrap();
        let top_sum = json_on["reinsurance_summary"]
            .as_object()
            .expect("scenarios JSON must include top-level reinsurance_summary");
        let (blk_id, blk_sum) = top_sum.iter().next().unwrap();
        let s0_blk = &json_on["scenarios"][0]["reinsurance_summary"][blk_id];
        let s1_blk = &json_on["scenarios"][1]["reinsurance_summary"][blk_id];
        let s0_prem = s0_blk["total_ceded_premium"].as_f64().unwrap();
        let s1_prem = s1_blk["total_ceded_premium"].as_f64().unwrap();
        assert!(s0_prem > 0.0 && s1_prem > 0.0);
        assert_eq!(
            blk_sum["scenario_weighting"]["scheme"].as_str(),
            Some("equal_weight")
        );
        assert_eq!(
            blk_sum["scenario_weighting"]["scenario_count"].as_u64(),
            Some(2)
        );
        assert_eq!(
            blk_sum["execution_totals"]["scenarios_executed"].as_u64(),
            Some(2)
        );
        assert!(
            (blk_sum["expected"]["ceded_premium"].as_f64().unwrap() - 0.5 * (s0_prem + s1_prem))
                .abs()
                < 1e-6,
            "multi-scenario expected.ceded_premium must equal per-scenario mean (never unlabelled cross-scenario sum)"
        );
        if let Some(s0_credits) = s0_blk["ending_reserve_credit"].as_object() {
            for (basis, v0) in s0_credits {
                let c0 = v0.as_f64().unwrap();
                let c1 = s1_blk["ending_reserve_credit"][basis].as_f64().unwrap();
                let exp_c = blk_sum["expected"]["ending_reserve_credit"][basis]
                    .as_f64()
                    .unwrap();
                assert!(
                    (exp_c - 0.5 * (c0 + c1)).abs() < 1e-6,
                    "expected ending_reserve_credit[{basis}] must equal per-scenario expectation, not scenario sum"
                );
            }
        }
        assert_eq!(
            man_on["reinsurance"]["config_path"].as_str(),
            Some("reinsurance/example.toml")
        );
        assert!(
            man_on["reinsurance"].get("blocks").is_none(),
            "multi-scenario manifest must populate multi_scenario_blocks instead of single-scenario blocks"
        );
        assert_eq!(
            man_on["reinsurance"]["multi_scenario_blocks"][blk_id],
            *blk_sum
        );

        // 3. `run-dirsa` shares the same pipeline and emits `reinsurance` provenance.
        let mut dirsa_cfg = make_cfg(true);
        dirsa_cfg["dirsa"] = serde_json::json!({
            "baseline_curve": "treasury_20251231",
            "shocks": [
                { "label": "base", "shifts": { "12": 0.0, "120": 0.0 } },
                { "label": "up100", "shifts": { "12": 0.01, "120": 0.01 } }
            ]
        });
        let cfg_dirsa = tmp.path().join("dirsa.json");
        std::fs::write(
            &cfg_dirsa,
            serde_json::to_string_pretty(&dirsa_cfg).unwrap(),
        )
        .unwrap();
        let out_dirsa = tmp.path().join("out_dirsa");
        let res_dirsa = Command::new(&bin)
            .args([
                "run-dirsa",
                "--config",
                cfg_dirsa.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dirsa.to_str().unwrap(),
            ])
            .output()
            .expect("spawn run-dirsa");
        let stdout_d = String::from_utf8_lossy(&res_dirsa.stdout);
        let stderr_d = String::from_utf8_lossy(&res_dirsa.stderr);
        assert!(
            res_dirsa.status.success(),
            "run-dirsa with reinsurance failed:\nSTDOUT:\n{stdout_d}\nSTDERR:\n{stderr_d}"
        );
        let completed_d = find_run_completed_event(&stdout_d);
        assert_additive_timing(&completed_d);
        assert_eq!(completed_d["timing"]["ledger_write_ms"].as_u64(), Some(0));
        let id_d = extract_run_id_from_stdout(&stdout_d);
        let man_d: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_dirsa.join("runs").join(format!("{id_d}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            man_d["reinsurance"]["matched_treaties"]["ul_standard"].as_str(),
            Some("COINS_001 (coinsurance)")
        );
        for (name, ev, man) in [
            ("run-dirsa", &completed_d, &man_d),
            ("run-scenarios", &completed_on, &man_on),
        ] {
            assert_eq!(man["reconciliation_mode"], "inline_invariants", "{name}");
            assert_eq!(
                ev["reconciliation_mode"], man["reconciliation_mode"],
                "{name}"
            );
            assert_eq!(
                ev["family_reconciliation_modes"], man["family_reconciliation_modes"],
                "{name}"
            );
            for fam in ["reserve_coverage", "reinsurance"] {
                let fm = &man["family_reconciliation_modes"][fam];
                assert_eq!(fm["effective"], "inline_invariants", "{name}: {fam}");
                assert_ne!(
                    fm.get("inline_unavailable").and_then(|v| v.as_bool()),
                    Some(true),
                    "{name}: {fam}"
                );
            }
            assert_eq!(
                man["reinsurance_verification"]["rei03_passed"], true,
                "{name}: REI-03"
            );
        }
        let out_df = tmp.path().join("out_dirsa_full");
        let res_df = Command::new(&bin)
            .args([
                "run-dirsa",
                "--config",
                cfg_dirsa.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_df.to_str().unwrap(),
                "--reconciliation-mode",
                "full_audit",
            ])
            .output()
            .expect("spawn run-dirsa full_audit");
        assert!(res_df.status.success());
        let stdout_df = String::from_utf8_lossy(&res_df.stdout);
        let ev_df = find_run_completed_event(&stdout_df);
        let id_df = extract_run_id_from_stdout(&stdout_df);
        let man_df: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_df.join("runs").join(format!("{id_df}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            (
                &man_df["reconciliation_mode"],
                &ev_df["reconciliation_mode"],
                &man_df["family_reconciliation_modes"]["reinsurance"]["effective"],
                &man_df["reinsurance_verification"]["rei03_passed"]
            ),
            (
                &serde_json::json!("full_audit"),
                &serde_json::json!("full_audit"),
                &serde_json::json!("full_audit"),
                &serde_json::json!(true)
            )
        );
    }

    #[test]
    fn reinsurance_e2e_refusals_fail_loudly() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();

        let assert_refused = |name: &str, cfg: &serde_json::Value, needle: &str| {
            let p = tmp.path().join(format!("{name}.json"));
            std::fs::write(&p, serde_json::to_string_pretty(cfg).unwrap()).unwrap();
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    p.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    tmp.path().join(format!("out_{name}")).to_str().unwrap(),
                    "--dry-run",
                ])
                .output()
                .expect("spawn rips-engine run");
            assert!(!out.status.success(), "{name}: expected non-zero exit");
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                combined.contains(needle),
                "{name}: expected '{needle}' in output, got:\n{combined}"
            );
        };

        // 1. Missing reinsurance_config file.
        assert_refused(
            "missing_file",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": "contracts/contracts.csv",
                "projection_months": 3,
                "products": ["ul_standard"],
                "reinsurance_config": "reinsurance/does_not_exist.toml"
            }),
            "does_not_exist.toml",
        );

        // 2. Unknown catalog product code (REQ-405).
        let bad_cat = tmp.path().join("bad_catalog.toml");
        std::fs::write(
            &bad_cat,
            "[[treaties]]\ntreaty_type = \"coinsurance\"\ntreaty_id = \"C1\"\n\
             ceded_percentage = 0.2\neffective_date = \"2024-01-01\"\n\
             [[assignments]]\ntreaty_id = \"C1\"\nproduct_codes = [\"NO_SUCH_PRODUCT\"]\n",
        )
        .unwrap();
        assert_refused(
            "unknown_catalog",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": "contracts/contracts.csv",
                "projection_months": 3,
                "products": ["ul_standard"],
                "reinsurance_config": bad_cat.to_str().unwrap()
            }),
            "NO_SUCH_PRODUCT",
        );

        // 3. Conflict with #450 dynamic_hedging (REQ-402).
        assert_refused(
            "conflict_hedging",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": "contracts/contracts.csv",
                "projection_months": 3,
                "products": ["ul_standard"],
                "reinsurance_config": "reinsurance/example.toml",
                "dynamic_hedging": {
                    "enabled": true,
                    "greek_target": "cte70",
                    "target_basis": "best_estimate",
                    "error_factor_e": 0.05
                }
            }),
            "dynamic_hedging",
        );

        // 4. Mid-run coinsurance effective_date > projection_date (REQ-401).
        let mid_run = tmp.path().join("mid_run.toml");
        std::fs::write(
            &mid_run,
            "[[treaties]]\ntreaty_type = \"coinsurance\"\ntreaty_id = \"C_LATE\"\n\
             ceded_percentage = 0.25\neffective_date = \"2026-06-01\"\n\
             [[assignments]]\ntreaty_id = \"C_LATE\"\nproduct_codes = [\"ul_standard\"]\n",
        )
        .unwrap();
        assert_refused(
            "mid_run_coins",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": "contracts/contracts.csv",
                "projection_months": 12,
                "products": ["ul_standard"],
                "reinsurance_config": mid_run.to_str().unwrap()
            }),
            "C_LATE",
        );

        // 5. Unsupported v1 product kind (VA_GROWTH, REQ-403).
        let va_csv = tmp.path().join("va_refuse.csv");
        std::fs::write(
            &va_csv,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             1,VA_GROWTH,55,M,NS,100000,100000,2026-01-01\n",
        )
        .unwrap();
        let va_reins = tmp.path().join("va_reins.toml");
        std::fs::write(
            &va_reins,
            "[[treaties]]\ntreaty_type = \"coinsurance\"\ntreaty_id = \"C_VA\"\n\
             ceded_percentage = 0.25\neffective_date = \"2024-01-01\"\n\
             [[assignments]]\ntreaty_id = \"C_VA\"\nproduct_codes = [\"VA_GROWTH\"]\n",
        )
        .unwrap();
        assert_refused(
            "unsupported_va",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": va_csv.to_str().unwrap(),
                "projection_months": 3,
                "products": ["VA_GROWTH"],
                "reinsurance_config": va_reins.to_str().unwrap()
            }),
            "DeferredAnnuity",
        );
    }

    // Spec 2A PR 3 (#628, #631 CTL, #632 QLT): E2E CLI Quality & Completeness Gates
    fn setup_quality_overlay_data(tmp: &std::path::Path) -> std::path::PathBuf {
        let root = common::synthetic_run_root();
        let real_data = root.join("data");
        std::os::unix::fs::symlink(root.join("config"), tmp.join("config")).unwrap();
        let overlay_data = tmp.join("data");
        std::fs::create_dir_all(overlay_data.join("assumptions/use-cases")).unwrap();
        std::fs::create_dir_all(overlay_data.join("tables/mortality")).unwrap();
        for e in std::fs::read_dir(&real_data).unwrap().map(Result::unwrap) {
            if e.file_name() != "assumptions" && e.file_name() != "tables" {
                std::os::unix::fs::symlink(e.path(), overlay_data.join(e.file_name())).unwrap();
            }
        }
        for e in std::fs::read_dir(real_data.join("tables"))
            .unwrap()
            .map(Result::unwrap)
        {
            if e.file_name() != "mortality" {
                std::os::unix::fs::symlink(
                    e.path(),
                    overlay_data.join("tables").join(e.file_name()),
                )
                .unwrap();
            }
        }
        for e in std::fs::read_dir(real_data.join("tables/mortality"))
            .unwrap()
            .map(Result::unwrap)
        {
            std::os::unix::fs::symlink(
                e.path(),
                overlay_data.join("tables/mortality").join(e.file_name()),
            )
            .unwrap();
        }
        for e in std::fs::read_dir(real_data.join("assumptions/use-cases"))
            .unwrap()
            .map(Result::unwrap)
        {
            let dst = overlay_data
                .join("assumptions/use-cases")
                .join(e.file_name());
            std::os::unix::fs::symlink(e.path(), dst).unwrap();
        }
        std::fs::write(
            overlay_data.join("only_m99_spot.csv"),
            "valuation_month,tenor_months,spot_rate\n99,12,0.04\n99,120,0.045\n",
        )
        .unwrap();
        std::fs::write(
            overlay_data.join("assumptions/use-cases/broken_step_curves_2025Q1.toml"),
            "bundle_id = \"broken_step_curves_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             description = \"Missing month-0 spot curve\"\n\
             [discount]\nmode = \"curves_per_step\"\ncurves_file = \"only_m99_spot.csv\"\n\
             [inflation]\nmode = \"Flat\"\nrate = 0.0\n[mortality]\ntable = \"2024_cso\"\n\
             [behavior.lapse.base]\ntable = \"lapse_simple\"\n",
        )
        .unwrap();
        overlay_data
    }

    #[test]
    fn result_quality_and_control_catalog_single_run_e2e_req504() {
        let bin = engine_binary();
        let tmp = tempfile::tempdir().unwrap();
        let overlay_data = setup_quality_overlay_data(tmp.path());
        let csv_path = tmp.path().join("two_pols.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             101,ul_standard,40,M,NS,200000,3600,2026-01-01\n\
             202,TERM_20,40,M,NS,100000,600,2026-01-01\n",
        )
        .unwrap();

        let invoke_run = |label: &str, cfg: &serde_json::Value| {
            let cfg_path = tmp.path().join(format!("{label}.json"));
            std::fs::write(&cfg_path, serde_json::to_string(cfg).unwrap()).unwrap();
            let out_dir = tmp.path().join(format!("out_{label}"));
            let args = [
                "run",
                "--config",
                cfg_path.to_str().unwrap(),
                "--data-dir",
                overlay_data.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--dry-run",
                "--write-monthly-json",
            ];
            let out = Command::new(&bin).args(args).output().expect("run");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "[{label}] failed:\n{stdout}");
            let events: Vec<serde_json::Value> = stdout
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            let done = events
                .iter()
                .find(|e| e["type"] == "run_completed")
                .unwrap()
                .clone();
            let m_raw = std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap();
            (
                events,
                done,
                serde_json::from_str::<serde_json::Value>(&m_raw).unwrap(),
            )
        };

        let (ok_ev, ok_done, ok_man) = invoke_run(
            "clean",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["best_estimate", "guaranteed_gpv"] }
            }),
        );
        assert!(!ok_ev.iter().any(|e| e["type"] == "validation_error"));
        assert_eq!(
            (
                ok_done["result_quality"].as_str(),
                ok_done["publication_status"].as_str()
            ),
            (Some("completed"), Some("eligible"))
        );
        assert_eq!(ok_done["failed_policies"], 0);
        assert_eq!(
            (
                ok_man["result_quality"].as_str(),
                ok_man["publication_status"].as_str()
            ),
            (Some("completed"), Some("eligible"))
        );
        let ok_sum = &ok_man["control_report"]["summary"];
        assert_eq!(
            (
                ok_sum["total_due"].as_u64(),
                ok_sum["not_evaluated_count"].as_u64(),
                ok_sum["failed_required_count"].as_u64()
            ),
            (Some(61), Some(0), Some(0))
        );
        assert_eq!(
            ok_man["assumption_dispositions"]["reconciled_post_march"],
            true
        );

        let (bad_ev, bad_done, bad_man) = invoke_run(
            "two_errors_one_policy",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard", "TERM_20"],
                "inner_loop": { "frequency": "Annual", "bases": ["best_estimate", "guaranteed_gpv"] },
                "basis_overrides": {
                    "best_estimate": "broken_step_curves_2025Q1",
                    "guaranteed_gpv": "broken_step_curves_2025Q1"
                }
            }),
        );
        let err_msg = bad_ev
            .iter()
            .find(|e| e["type"] == "validation_error")
            .unwrap()["message"]
            .as_str()
            .unwrap();
        assert!(
            err_msg.contains("2 ERROR-severity diagnostic(s)")
                && err_msg.contains("ReserveCalculationFailed × 2")
        );
        assert_eq!(bad_done["status"], "completed");
        assert_eq!(
            (
                bad_done["result_quality"].as_str(),
                bad_done["publication_status"].as_str()
            ),
            (Some("incomplete"), Some("blocked"))
        );
        assert_eq!(
            (
                bad_done["successful_policies"].as_u64(),
                bad_done["failed_policies"].as_u64()
            ),
            (Some(1), Some(1))
        );
        assert_eq!(
            (
                bad_man["result_quality"].as_str(),
                bad_man["publication_status"].as_str()
            ),
            (Some("incomplete"), Some("blocked"))
        );
        assert_eq!(
            (
                bad_man["failed_policies"].as_u64(),
                bad_man["diagnostic_rollup"]["error_count"].as_u64()
            ),
            (Some(1), Some(2))
        );
        assert_eq!(
            bad_man["diagnostic_rollup"]["categories"]["ReserveCalculationFailed"]["affected_policy_scenario_pairs"],
            1
        );
    }

    #[test]
    fn result_quality_qlt03_completeness_gate_across_dirsa_and_scenarios_e2e_req505() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();

        // Policy 101 (`ul_standard`, age 35, $100k face, $2,500 Annual premium) + 202 (`TERM_20`).
        // Under `index_linked` crediting: at 4%-5% UST, AV (~$2.2k) stays under the synthetic age-35 CVAT NSP limit (~$3.57k);
        // in scenario_index 1 (`UST = 80.0`), AV compounds past $10k and breaches `tax_7702_violation = 0.05` ONLY in scenario 1.
        let csv_path = tmp.path().join("scen_pols.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
             101,ul_standard,35,M,NS,100000,2500,Annual,2026-01-01\n\
             202,TERM_20,40,M,NS,100000,600,Annual,2026-01-01\n",
        )
        .unwrap();

        let read_json = |dir: &std::path::Path, want_scen: bool, ctx: &str| -> serde_json::Value {
            for e in std::fs::read_dir(dir.join("runs"))
                .expect(ctx)
                .map(Result::unwrap)
            {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.ends_with(".json") && (name.ends_with("_scenarios.json") == want_scen) {
                    return serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap())
                        .unwrap();
                }
            }
            panic!("missing json (scenarios={want_scen}): {ctx}");
        };

        let write_airg_dir = |name: &str, include_bad_mid: bool| -> std::path::PathBuf {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let hdr = "Scenario,Period1,Period2,Period3,Period4,Period5,Period6,Period7\n";
            let cols = |r: &str| std::iter::repeat_n(r, 7).collect::<Vec<_>>().join(",");
            let ust = if include_bad_mid {
                format!(
                    "{hdr}1,{}\n2,{}\n3,{}\n",
                    cols("0.04"),
                    cols("80.0"),
                    cols("0.05")
                )
            } else {
                format!("{hdr}1,{}\n2,{}\n", cols("0.04"), cols("0.05"))
            };
            std::fs::write(dir.join("UST_3m.csv"), &ust).unwrap();
            std::fs::write(dir.join("UST_10y.csv"), &ust).unwrap();
            dir
        };

        let make_scen_cfg = |research_exc: Option<serde_json::Value>| {
            let mut cfg = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard", "TERM_20"],
                "credited_rate_strategies": { "ul_standard": { "kind": "index_linked", "index_spread": 0.0 } },
                "error_thresholds": { "tax_7702_violation": 0.05 },
                "model_risk": { "cte_level": 0.5, "epsilons": [0.0] }
            });
            if let Some(exc) = research_exc {
                cfg["research_exception"] = exc;
            }
            cfg
        };

        let run_scen_case = |label: &str, scen_dir: &std::path::Path, cfg: &serde_json::Value| {
            let cfg_path = tmp.path().join(format!("scen_{label}.json"));
            std::fs::write(&cfg_path, serde_json::to_string(cfg).unwrap()).unwrap();
            let out_dir = tmp.path().join(format!("scen_out_{label}"));
            let args = [
                "run-scenarios",
                "--config",
                cfg_path.to_str().unwrap(),
                "--scenario-dir",
                scen_dir.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ];
            let out = Command::new(&bin)
                .args(args)
                .output()
                .expect("run-scenarios");
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            (
                out.status.code(),
                stdout.clone(),
                read_json(&out_dir, true, &stdout),
                read_json(&out_dir, false, &stdout),
            )
        };

        let clean_airg = write_airg_dir("airg_clean_2", false);
        let mixed_airg = write_airg_dir("airg_mixed_3", true);

        // 1. Clean 2-scenario reference: Completed + Eligible, model_risk sample_count == 2.
        let (ref_code, ref_out, ref_scen, ref_man) =
            run_scen_case("clean_ref", &clean_airg, &make_scen_cfg(None));
        assert_eq!(ref_code, Some(0), "{ref_out}");
        assert!(matches!(
            ref_man["result_quality"].as_str(),
            Some("completed" | "completed_with_warnings")
        ));
        assert!(matches!(
            ref_man["publication_status"].as_str(),
            Some("eligible" | "eligible_with_disclosures")
        ));
        assert_eq!(
            ref_scen["model_risk"]["metrics"]["final_total_account_value"]["sample_count"],
            2
        );
        let ref_av_mean = ref_scen["model_risk"]["metrics"]["final_total_account_value"]["mean"]
            .as_f64()
            .unwrap();
        assert!(ref_av_mean > 50.0);

        // 2. Production 3-scenario run (scenario_index 1 incomplete): blocks model_risk & exits 2.
        let (blk_code, blk_out, blk_scen, blk_man) =
            run_scen_case("prod_blocked", &mixed_airg, &make_scen_cfg(None));
        assert_eq!(
            blk_code,
            Some(2),
            "incomplete production distribution must exit 2: {blk_out}"
        );
        assert!(
            blk_out.contains("\"type\":\"validation_error\"")
                && blk_out.contains("\"type\":\"run_failed\"")
        );
        assert!(blk_scen.get("model_risk").is_none());
        assert_eq!(blk_scen["omitted_scenario_ids"], serde_json::json!([1]));
        assert_eq!(
            (
                blk_scen["scenarios"][1]["result_quality"].as_str(),
                blk_scen["scenarios"][1]["failed_policies"].as_u64()
            ),
            (Some("incomplete"), Some(1))
        );
        assert_eq!(
            (
                blk_man["result_quality"].as_str(),
                blk_man["publication_status"].as_str()
            ),
            (Some("incomplete"), Some("blocked"))
        );
        assert_eq!(
            (
                blk_man["total_policies"].as_u64(),
                blk_man["successful_policies"].as_u64(),
                blk_man["failed_policies"].as_u64()
            ),
            (Some(6), Some(5), Some(1))
        );

        // 3. Authorized research override (`allow_incomplete_distributions: true`): excludes scenario 1 (never 0.0-filled).
        let (res_code, res_out, res_scen, res_man) = run_scen_case(
            "research_override",
            &mixed_airg,
            &make_scen_cfg(Some(serde_json::json!({
                "actor": "actuarial-research@example.com",
                "reason": "Exclude corrupt scenario 1 series in exploratory sweep",
                "scope": "QLT-02,QLT-03",
                "approved_at": "2026-12-12T12:00:00Z",
                "allow_incomplete_distributions": true
            }))),
        );
        assert_eq!(
            res_code,
            Some(0),
            "authorized research override must exit 0: {res_out}"
        );
        assert_eq!(
            (
                res_man["result_quality"].as_str(),
                res_man["publication_status"].as_str()
            ),
            (Some("incomplete"), Some("research_only"))
        );
        let disc = &res_man["completeness_disclosure"];
        assert_eq!(
            (
                disc["expected_scenarios"].as_u64(),
                disc["included_scenarios"].as_u64()
            ),
            (Some(3), Some(2))
        );
        assert_eq!(disc["omitted_scenario_ids"], serde_json::json!([1]));
        assert_eq!(disc["effective_uniform_weight"], 0.5);
        assert_eq!(
            res_scen["model_risk"]["metrics"]["final_total_account_value"]["sample_count"],
            2
        );
        let res_av_mean = res_scen["model_risk"]["metrics"]["final_total_account_value"]["mean"]
            .as_f64()
            .unwrap();
        assert!(
            (res_av_mean - ref_av_mean).abs() < 1e-9,
            "expected {ref_av_mean}, got {res_av_mean}"
        );

        // 4. `run-dirsa` CLI subcommand also enforces QLT-03 (`RILA_BUFFER` lacks equity in DIRSA -> exit 2).
        let rila_csv = tmp.path().join("rila_pols.csv");
        std::fs::write(
            &rila_csv,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
             9201,RILA_BUFFER,60,M,NS,0,100000,Annual,2026-01-01\n\
             9202,RILA_BUFFER,65,F,NS,0,150000,Annual,2026-01-01\n",
        )
        .unwrap();
        let dirsa_cfg_path = tmp.path().join("dirsa_blocked.json");
        std::fs::write(
            &dirsa_cfg_path,
            serde_json::to_string(&serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": rila_csv.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["RILA_BUFFER"],
                "model_risk": { "cte_level": 0.5, "epsilons": [0.0] },
                "dirsa": {
                    "baseline_curve": "treasury_20251231",
                    "shocks": [
                        { "label": "base", "shifts": { "12": 0.0 } },
                        { "label": "up_100bp", "shifts": { "12": 0.01 } }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let dirsa_out_dir = tmp.path().join("dirsa_out_blocked");
        let dirsa_args = [
            "run-dirsa",
            "--config",
            dirsa_cfg_path.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--output-dir",
            dirsa_out_dir.to_str().unwrap(),
        ];
        let dirsa_out = Command::new(&bin)
            .args(dirsa_args)
            .output()
            .expect("run-dirsa");
        let dirsa_stdout = String::from_utf8_lossy(&dirsa_out.stdout);
        assert_eq!(dirsa_out.status.code(), Some(2), "{dirsa_stdout}");
        let dirsa_scen = read_json(&dirsa_out_dir, true, &dirsa_stdout);
        let dirsa_man = read_json(&dirsa_out_dir, false, &dirsa_stdout);
        assert!(dirsa_scen.get("model_risk").is_none());
        assert_eq!(
            dirsa_scen["omitted_scenario_ids"],
            serde_json::json!([0, 1])
        );
        assert_eq!(dirsa_man["failed_policies"], 4);
    }

    #[test]
    fn assumption_disposition_preflight_research_override_and_warm_pool_isolation_e2e() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;

        let bin = engine_binary();
        let tmp = tempfile::tempdir().unwrap();
        let overlay_data = setup_quality_overlay_data(tmp.path());

        // Add a truncated mortality table (stops at attained age 75 with q=0.05 < 1.0)
        // and two synthetic bundles exercising ASM-02 and ASM-03 false-credit prevention.
        let trunc_dir = overlay_data.join("tables/mortality/mort_trunc_75");
        std::fs::create_dir_all(&trunc_dir).unwrap();
        let mut trunc_csv = String::from("Issue_Age,Duration,Rate\n");
        for dur in 1..=36 {
            trunc_csv.push_str(&format!("40,{dur},0.05\n"));
        }
        std::fs::write(trunc_dir.join("m_ns.csv"), trunc_csv).unwrap();
        std::fs::write(
            overlay_data.join("assumptions/use-cases/trunc_mort_2025Q1.toml"),
            "bundle_id = \"trunc_mort_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.04\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"mort_trunc_75\"\n[behavior.lapse.base]\ntable = \"lapse_simple\"\n",
        )
        .unwrap();
        std::fs::write(
            overlay_data.join("assumptions/use-cases/topup_flag_2025Q1.toml"),
            "bundle_id = \"topup_flag_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.04\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n[behavior.lapse.base]\ntable = \"lapse_simple\"\n\
             [behavior.lapse.shock]\npolicy_year = 11\nmultiplier = 2.5\n\
             [behavior.lapse.dynamic]\ntype = \"itm_sensitive\"\nformula = \"base * 1.2\"\n\
             [behavior.premium_funding]\npattern = \"PayToTarget\"\nlapse_prevention_top_up = true\n\
             [credited_rate]\nstrategy = \"Portfolio\"\n",
        )
        .unwrap();
        let pa_path = tmp.path().join("lp_overlay.toml");
        std::fs::write(&pa_path, "[lapse_prevention]\nmax_annual_top_up = 5000.0\n").unwrap();

        let csv_path = tmp.path().join("one_ul.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             101,ul_standard,40,M,NS,200000,3600,2026-01-01\n",
        )
        .unwrap();

        let run_cli = |label: &str, cfg: &serde_json::Value| {
            let cfg_path = tmp.path().join(format!("{label}.json"));
            std::fs::write(&cfg_path, serde_json::to_string(cfg).unwrap()).unwrap();
            let out_dir = tmp.path().join(format!("out_{label}"));
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    overlay_data.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("run");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                out_dir,
            )
        };

        // 1a. Strict production preflight rejects `pricing_2025Q1` (ASM-03) before month 0.
        let (code_p, out_p, _) = run_cli(
            "strict_pricing",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard"],
                "outer_loop_assumption_bundle": "pricing_2025Q1"
            }),
        );
        assert_eq!(code_p, Some(1), "{out_p}");
        for key in [
            "behavior.lapse.shock",
            "behavior.lapse.dynamic",
            "behavior.premium_funding",
            "behavior.premium_funding.lapse_prevention_top_up",
            "credited_rate",
            "assumption coverage gap (ASM-02)",
        ] {
            assert!(out_p.contains(key), "missing {key} in:\n{out_p}");
        }

        // 1b. False-credit guard: `lapse_prevention_top_up = true` STILL fails strict preflight
        // even when `projection_assumptions` enables `[lapse_prevention]`.
        let (code_lp, out_lp, _) = run_cli(
            "strict_topup_with_pa",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard"],
                "outer_loop_assumption_bundle": "topup_flag_2025Q1",
                "projection_assumptions": pa_path.to_str().unwrap()
            }),
        );
        assert_eq!(code_lp, Some(1), "{out_lp}");
        assert!(out_lp.contains("behavior.premium_funding.lapse_prevention_top_up"));

        // 1c. Truncated mortality table missing final ages fails strict preflight (ASM-02).
        let (code_tr, out_tr, _) = run_cli(
            "strict_trunc_mort",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard"],
                "outer_loop_assumption_bundle": "trunc_mort_2025Q1"
            }),
        );
        assert_eq!(code_tr, Some(1), "{out_tr}");
        assert!(
            out_tr.contains("assumption coverage gap (ASM-02)") && out_tr.contains("mort_trunc_75")
        );

        // 2. Governed research override (`scope: "ASM-03", allow_unsupported_assumptions: true`)
        // executes as `research_only`, records `UnsupportedAssumption` warning, and keeps
        // bundle `lapse_prevention_top_up` `unsupported` alongside `projection_assumptions.lapse_prevention` `applied`.
        let research_exc = serde_json::json!({
            "actor": "actuarial-research@example.com",
            "reason": "Sandbox dynamic/top-up exploration",
            "scope": "ASM-03",
            "approved_at": "2026-12-13T12:00:00Z",
            "allow_unsupported_assumptions": true
        });
        let (code_ro, out_ro, _) = run_cli(
            "research_topup_with_pa",
            &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard"],
                "outer_loop_assumption_bundle": "topup_flag_2025Q1",
                "projection_assumptions": pa_path.to_str().unwrap(),
                "research_exception": research_exc
            }),
        );
        assert_eq!(code_ro, Some(0), "{out_ro}");
        let done_ro: serde_json::Value = out_ro
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|e| e["type"] == "run_completed")
            .unwrap();
        assert_eq!(
            (
                done_ro["result_quality"].as_str(),
                done_ro["publication_status"].as_str()
            ),
            (Some("completed_with_warnings"), Some("research_only"))
        );
        let man_ro: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(done_ro["manifest_path"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            man_ro["diagnostic_rollup"]["categories"]["UnsupportedAssumption"]["warning_count"],
            5
        );
        let recs = man_ro["assumption_dispositions"]["records"]
            .as_array()
            .unwrap();
        assert_eq!(
            recs.iter()
                .find(|r| r["input_key"] == "behavior.premium_funding.lapse_prevention_top_up")
                .unwrap()["disposition"],
            "unsupported"
        );
        assert_eq!(
            recs.iter()
                .find(|r| r["input_key"] == "projection_assumptions.lapse_prevention")
                .unwrap()["disposition"],
            "applied"
        );

        // 3. Warm-pool same-process isolation (`serve-jobs`, #635 Acceptance #3):
        // Two consecutive research jobs in ONE OS process emit identical ASM-03 warnings
        // (zero process-global suppression), and a third strict job in the same process fails exit 1.
        let warm_research_cfg = tmp.path().join("warm_research.json");
        std::fs::write(
            &warm_research_cfg,
            serde_json::to_string(&serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard"],
                "outer_loop_assumption_bundle": "topup_flag_2025Q1",
                "research_exception": research_exc
            }))
            .unwrap(),
        )
        .unwrap();
        let warm_strict_cfg = tmp.path().join("warm_strict.json");
        std::fs::write(
            &warm_strict_cfg,
            serde_json::to_string(&serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 6,
                "parallel": false,
                "products": ["ul_standard"],
                "outer_loop_assumption_bundle": "topup_flag_2025Q1"
            }))
            .unwrap(),
        )
        .unwrap();

        let mut child = Command::new(&bin)
            .args(["serve-jobs"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn serve-jobs");
        let mut stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let ready: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ready["type"], "worker_ready");

        let mut submit_warm = |job_id: &str, cfg_file: &std::path::Path| {
            let job_out = tmp.path().join(format!("warm_out_{job_id}"));
            let req = serde_json::json!({
                "command": "run",
                "config": cfg_file,
                "data_dir": overlay_data,
                "output_dir": job_out,
                "job_id": job_id,
                "dry_run": true,
                "write_monthly_json": true
            });
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut events = Vec::new();
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0, "unexpected EOF");
                let ev: serde_json::Value = serde_json::from_str(&line).unwrap();
                let is_done = ev["type"] == "job_done";
                events.push(ev);
                if is_done {
                    break;
                }
            }
            events
        };

        let j1 = submit_warm("job-1", &warm_research_cfg);
        let j2 = submit_warm("job-2", &warm_research_cfg);
        let j3 = submit_warm("job-3", &warm_strict_cfg);
        drop(stdin);
        assert!(child.wait().unwrap().success());

        for (idx, evs) in [(1, &j1), (2, &j2)] {
            let done_ev = evs.last().unwrap();
            assert_eq!(done_ev["exit_code"], 0, "job-{idx}: {evs:?}");
            if idx == 2 {
                assert_eq!(done_ev["cache_hit"], true, "job-2 must reuse warm cache");
            }
            let asm_phases = evs
                .iter()
                .filter(|e| {
                    e["type"] == "phase"
                        && e["message"]
                            .as_str()
                            .is_some_and(|d| d.contains("research_exception (ASM-03)"))
                })
                .count();
            assert_eq!(
                asm_phases, 5,
                "job-{idx} must emit all 5 ASM-03 phase warnings without cross-job suppression"
            );
            let rc = evs.iter().find(|e| e["type"] == "run_completed").unwrap();
            let man: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(rc["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap();
            assert_eq!(man["publication_status"], "research_only");
            assert_eq!(
                man["diagnostic_rollup"]["categories"]["UnsupportedAssumption"]["warning_count"],
                5
            );
        }
        assert_eq!(j3.last().unwrap()["exit_code"], 1);
        assert!(j3.iter().any(|e| e["type"] == "validation_error"));
    }

    #[test]
    fn valuation_versioning_val01_to_val03_edition_transition_and_tail_e2e_req639() {
        let (bin, root, tmp) = (
            engine_binary(),
            common::synthetic_run_root(),
            tempfile::tempdir().unwrap(),
        );
        let overlay_data = setup_quality_overlay_data(tmp.path());

        std::fs::remove_file(overlay_data.join("valuation-methods")).unwrap();
        std::fs::create_dir_all(overlay_data.join("valuation-methods")).unwrap();
        let mut lib_toml =
            std::fs::read_to_string(root.join("data/valuation-methods/library.toml")).unwrap();
        lib_toml.push_str(
            "\n[[methods]]\nname = \"vm20_cf_edition_test\"\nedition = \"2025\"\n\
             recipe = { guaranteed_policy_premium = \"keep_in_force\", reserve_formula = \"pv_benefits_minus_pv_premiums\", projection_basis = \"current\", projections = { kind = \"named\", paths = [{ name = \"reprojected\", anchor = { kind = \"at_valuation\" } }] }, valuation_premium = { kind = \"cash_flow_method\" }, floors = { stack = [] } }\n\
             [[methods]]\nname = \"vm20_cf_edition_test\"\nedition = \"2027\"\n\
             recipe = { guaranteed_policy_premium = \"keep_in_force\", reserve_formula = \"pv_benefits_minus_pv_premiums\", projection_basis = \"current\", projections = { kind = \"named\", paths = [{ name = \"reprojected\", anchor = { kind = \"at_valuation\" } }] }, valuation_premium = { kind = \"cash_flow_method\" }, floors = { stack = [{ kind = \"fixed_amount\", amount = 100.0 }] } }\n",
        );
        std::fs::write(
            overlay_data.join("valuation-methods/library.toml"),
            lib_toml,
        )
        .unwrap();

        std::fs::remove_file(overlay_data.join("products")).unwrap();
        std::fs::create_dir_all(overlay_data.join("products")).unwrap();
        for e in std::fs::read_dir(root.join("data/products"))
            .unwrap()
            .map(Result::unwrap)
        {
            std::os::unix::fs::symlink(e.path(), overlay_data.join("products").join(e.file_name()))
                .unwrap();
        }
        let mut ul_toml = std::fs::read_to_string(root.join("data/products/ul_standard.toml"))
            .unwrap()
            .replace(
                "product_id = \"UL_Synthetic_Standard\"",
                "product_id = \"ul_edition_test\"",
            );
        ul_toml.push_str(
            "\n[[valuation_rules]]\nrule_id = \"stat_2025_legacy\"\nbasis = \"statutory\"\nmethod = \"vm20_cf_edition_test\"\nedition = \"2025\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"\n\
             applicability = { valuation_date_from = \"2027-01-01\", issue_date_to = \"2026-12-31\", business_scope = \"prospective_issues\", requires_election = { key = \"vm20_2027_transition\", value = \"prospective_only\" } }\n\
             [[valuation_rules]]\nrule_id = \"stat_2027_new\"\nbasis = \"statutory\"\nmethod = \"vm20_cf_edition_test\"\nedition = \"2027\"\nassumption_set = \"ul_standard_statutory_2025Q1\"\n\
             applicability = { valuation_date_from = \"2027-01-01\", issue_date_from = \"2027-01-01\", business_scope = \"prospective_issues\", requires_election = { key = \"vm20_2027_transition\", value = \"prospective_only\" } }\n\
             [[valuation_rules]]\nrule_id = \"stat_2027_retro\"\nbasis = \"statutory\"\nmethod = \"vm20_cf_edition_test\"\nedition = \"2027\"\nassumption_set = \"ul_standard_statutory_2025Q1\"\n\
             applicability = { valuation_date_from = \"2027-01-01\", business_scope = \"all_inforce\", requires_election = { key = \"vm20_2027_transition\", value = \"retrospective_all\" } }\n",
        );
        std::fs::write(overlay_data.join("products/ul_edition_test.toml"), ul_toml).unwrap();

        let csv_path = tmp.path().join("edition_cohorts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             101,ul_edition_test,30,M,NS,100000,4000,2026-06-15\n\
             102,ul_edition_test,30,M,NS,100000,4000,2027-02-01\n",
        )
        .unwrap();

        let run_cli = |label: &str, cfg: &serde_json::Value| {
            let (cfg_path, out_dir) = (
                tmp.path().join(format!("{label}.json")),
                tmp.path().join(format!("out_{label}")),
            );
            std::fs::write(&cfg_path, serde_json::to_string(cfg).unwrap()).unwrap();
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    overlay_data.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("rips-engine run");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                out_dir,
            )
        };
        let load_man = |stdout: &str| -> (serde_json::Value, serde_json::Value) {
            let done = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "run_completed")
                .unwrap();
            let man = serde_json::from_str(
                &std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap();
            (done, man)
        };
        let make_ul_cfg = |elections: serde_json::Value| {
            serde_json::json!({
                "projection_date": "2027-03-31", "contract_file": csv_path, "projection_months": 3,
                "parallel": false, "products": ["ul_edition_test"], "audit": { "policy_ids": ["101", "102"] },
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }, "valuation_elections": elections
            })
        };

        // 1. Prospective 2025 vs 2027 issue-cohort split in a single ALM block (#639 Acceptance #1 & #2).
        let (code_p, out_p, out_dir_p) = run_cli(
            "prospective_split",
            &make_ul_cfg(serde_json::json!({ "vm20_2027_transition": "prospective_only" })),
        );
        assert_eq!(code_p, Some(0), "{out_p}");
        let (done_p, man_p) = load_man(&out_p);
        assert_eq!(done_p["blocks_processed"], 1);
        assert_eq!(man_p["publication_status"], "eligible");
        assert_eq!(man_p["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(man_p["control_report"]["summary"]["total_due"], 61);
        for cid in ["VAL-01", "VAL-02", "VAL-03"] {
            let st = man_p["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {man_p}");
        }
        let rules_p = &man_p["resolved_valuation_rules"];
        assert_eq!(
            rules_p["ul_edition_test@c1_stat_2025_legacy"]["statutory"]["edition"],
            "2025"
        );
        assert_eq!(
            rules_p["ul_edition_test@c2_stat_2027_new"]["statutory"]["edition"],
            "2027"
        );
        let checks_p = man_p["valuation_verification"]["constraint_checks"]
            .as_array()
            .unwrap();
        let c101 = checks_p
            .iter()
            .find(|c| c["scope"] == "policy:101:m0:statutory")
            .unwrap();
        let c102 = checks_p
            .iter()
            .find(|c| c["scope"] == "policy:102:m0:statutory")
            .unwrap();
        assert!(
            c101["raw_reserve"].as_f64().unwrap() < 0.0
                && c101["floored_reserve"] == c101["raw_reserve"]
                && c101["negative_permitted"] == true
                && c101["binding_floor_name"].is_null()
        );
        assert!(
            c102["raw_reserve"].as_f64().unwrap() < 100.0
                && (c102["floored_reserve"].as_f64().unwrap() - 100.0).abs() < 1e-9
                && c102["negative_permitted"] == false
                && c102["binding_floor_name"] == "fixed_amount"
        );

        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                overlay_data.to_str().unwrap(),
                "--output-dir",
                out_dir_p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(insp.status.success());
        let insp_json: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        assert_eq!(
            insp_json["runs"][0]["resolved_valuation_rules"]["ul_edition_test@c2_stat_2027_new"]["statutory"]
                ["edition"],
            "2027"
        );

        // 2. Retrospective election collapses both policies into edition "2027" without cohort splitting.
        let (code_r, out_r, _) = run_cli(
            "retrospective_all",
            &make_ul_cfg(serde_json::json!({ "vm20_2027_transition": "retrospective_all" })),
        );
        assert_eq!(code_r, Some(0), "{out_r}");
        let (_, man_r) = load_man(&out_r);
        assert_eq!(
            man_r["resolved_valuation_rules"]["ul_edition_test"]["statutory"]["policy_count"],
            2
        );
        assert!(
            man_r["resolved_valuation_rules"]["ul_edition_test"]["statutory"]["cohort_id"]
                .is_null()
        );
        let r101 = man_r["valuation_verification"]["constraint_checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["scope"] == "policy:101:m0:statutory")
            .unwrap();
        assert_eq!(r101["binding_floor_name"], "fixed_amount");

        // 3. Strict preflight refusal on applicability gap and on unrecognized election key.
        let (code_gap, out_gap, _) =
            run_cli("missing_election_gap", &make_ul_cfg(serde_json::json!({})));
        assert_eq!(code_gap, Some(1), "{out_gap}");
        assert!(out_gap.contains("VAL-01 applicability gap"));

        let (code_typo, out_typo, _) = run_cli(
            "unknown_election_key",
            &make_ul_cfg(
                serde_json::json!({ "vm20_2027_transition": "prospective_only", "typo_key": "x" }),
            ),
        );
        assert_eq!(code_typo, Some(1), "{out_typo}");
        assert!(out_typo.contains("unrecognized key(s)") && out_typo.contains("typo_key"));

        // 4. Multi-scenario TERM_20 cross-form equivalence & 7-scenario non-integer CTE70 tail (0.30 * 7 = 2.1).
        let term_csv = tmp.path().join("term_only.csv");
        std::fs::write(
            &term_csv,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             201,TERM_20,40,M,NS,100000,600,2026-01-01\n",
        )
        .unwrap();
        let scen_dir = tmp.path().join("seven_scens");
        std::fs::create_dir_all(&scen_dir).unwrap();
        let mut ust = String::from("Scenario,Period1,Period2,Period3,Period4\n");
        for (i, r) in ["0.02", "0.025", "0.03", "0.035", "0.04", "0.05", "0.06"]
            .iter()
            .enumerate()
        {
            ust.push_str(&format!("{},{r},{r},{r},{r}\n", i + 1));
        }
        std::fs::write(scen_dir.join("UST_3m.csv"), &ust).unwrap();
        std::fs::write(scen_dir.join("UST_10y.csv"), &ust).unwrap();
        let (scen_cfg, scen_out) = (
            tmp.path().join("term_scen.json"),
            tmp.path().join("out_term_scen"),
        );
        std::fs::write(
            &scen_cfg,
            serde_json::to_string(&serde_json::json!({
                "projection_date": "2026-01-01", "contract_file": term_csv, "projection_months": 3,
                "parallel": false, "products": ["TERM_20"], "model_risk": { "cte_level": 0.70, "epsilons": [0.0] }
            }))
            .unwrap(),
        )
        .unwrap();
        let out_s = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                scen_cfg.to_str().unwrap(),
                "--scenario-dir",
                scen_dir.to_str().unwrap(),
                "--data-dir",
                overlay_data.to_str().unwrap(),
                "--output-dir",
                scen_out.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out_s.status.success());
        let man_s: serde_json::Value = std::fs::read_dir(scen_out.join("runs"))
            .unwrap()
            .map(Result::unwrap)
            .find(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.ends_with(".json") && !n.ends_with("_scenarios.json")
            })
            .map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap())
            .unwrap();
        let cf = &man_s["valuation_verification"]["cross_form_checks"][0];
        assert_eq!(
            (
                cf["opening_reserve_zero"].as_bool(),
                cf["terminal_endowment_matched"].as_bool()
            ),
            (Some(true), Some(true))
        );
        assert!(
            cf["max_abs_diff_prospective_vs_retrospective"]
                .as_f64()
                .unwrap()
                < 1e-9
        );
        let tails = man_s["valuation_verification"]["tail_audits"]
            .as_array()
            .unwrap();
        for conv in ["fractional_boundary_cvar", "discrete_worst_k_ceiling"] {
            assert!(
                tails.iter().any(|t| t["convention"] == conv
                    && t["is_noninteger_tail"] == true
                    && t["discrete_tail_count"] == 3),
                "missing non-integer tail audit for {conv}: {tails:?}"
            );
        }
    }

    #[test]
    fn numerical_policy_end_to_end_preflight_governance_and_inspect() {
        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let data_dir = root.join("data");
        let tmp = tempfile::tempdir().expect("tempdir");

        let csv_path = tmp.path().join("num_policy_contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             201,ul_standard,35,M,NS,100000,3000,2026-01-01\n",
        )
        .unwrap();

        let tight_toml = tmp.path().join("tight.toml");
        std::fs::write(
            &tight_toml,
            "policy_version = \"2026.12.1-tight\"\n[metrics.statutory_reserve.deterministic]\nabs_tol = 1e-8\nrel_tol = 1e-10\n",
        )
        .unwrap();
        let unknown_toml = tmp.path().join("unknown.toml");
        std::fs::write(
            &unknown_toml,
            "[metrics.unknown_metric.deterministic]\nabs_tol = 1e-6\nrel_tol = 1e-9\n",
        )
        .unwrap();
        let bit_toml = tmp.path().join("bit_tamper.toml");
        std::fs::write(
            &bit_toml,
            "[metrics.golden_bit_identity.deterministic]\nabs_tol = 1e-12\nrel_tol = 0.0\n",
        )
        .unwrap();
        let relax_toml = tmp.path().join("relax.toml");
        std::fs::write(
            &relax_toml,
            "[metrics.statutory_reserve.deterministic]\nabs_tol = 0.5\nrel_tol = 1e-9\n",
        )
        .unwrap();

        let run_cli = |label: &str, cfg: &serde_json::Value| {
            let (cfg_path, out_dir) = (
                tmp.path().join(format!("{label}.json")),
                tmp.path().join(format!("out_{label}")),
            );
            std::fs::write(&cfg_path, serde_json::to_string(cfg).unwrap()).unwrap();
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("rips-engine run");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                out_dir,
            )
        };
        let load_man = |stdout: &str| -> serde_json::Value {
            let done = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "run_completed")
                .unwrap();
            serde_json::from_str(
                &std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap()
        };
        let base_cfg = |policy_file: Option<&Path>, exc: Option<serde_json::Value>| {
            let mut obj = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path,
                "projection_months": 3,
                "parallel": false,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            });
            if let Some(p) = policy_file {
                obj["numerical_policy_file"] = serde_json::json!(p.to_str().unwrap());
            }
            if let Some(e) = exc {
                obj["research_exception"] = e;
            }
            obj
        };

        // 1. Default compiled NumericalPolicy on a clean run -> Eligible + v2026.12.5 (21 controls).
        let (code_def, out_def, _) = run_cli("default", &base_cfg(None, None));
        assert_eq!(code_def, Some(0), "{out_def}");
        let man_def = load_man(&out_def);
        assert_eq!(man_def["publication_status"], "eligible");
        assert_eq!(man_def["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(man_def["control_report"]["summary"]["total_due"], 61);
        for cid in ["NUM-01", "NUM-02", "NUM-03"] {
            let st = man_def["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {man_def}");
        }
        assert_eq!(
            man_def["numerical_policy"]["policy_version"],
            actuarial_math::common::CURRENT_NUMERICAL_POLICY_VERSION
        );
        let parsed_policy: actuarial_math::common::NumericalPolicy =
            serde_json::from_value(man_def["numerical_policy"].clone()).unwrap();
        actuarial_math::common::NumericalPolicy::from_manifest_snapshot(&parsed_policy)
            .expect("manifest numerical_policy replays cleanly");

        // 2. Tightened TOML override -> Eligible, override_file_hash recorded, inspect exposes policy.
        let (code_tight, out_tight, out_dir_tight) =
            run_cli("tight", &base_cfg(Some(&tight_toml), None));
        assert_eq!(code_tight, Some(0), "{out_tight}");
        let man_tight = load_man(&out_tight);
        assert_eq!(man_tight["publication_status"], "eligible");
        assert_eq!(
            man_tight["numerical_policy"]["policy_version"],
            "2026.12.1-tight"
        );
        assert!(
            man_tight["numerical_policy"]["override_file_hash"]
                .as_str()
                .is_some_and(|h| h.len() == 64)
        );
        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir_tight.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        assert_eq!(
            cat["runs"][0]["numerical_policy"]["policy_version"],
            "2026.12.1-tight"
        );

        // 3. Unknown metric in TOML override -> preflight refusal (exit 1).
        let (code_unk, out_unk, _) = run_cli("unknown", &base_cfg(Some(&unknown_toml), None));
        assert_eq!(code_unk, Some(1), "{out_unk}");
        assert!(out_unk.contains("unknown numerical metric"), "{out_unk}");

        // 4. Overriding golden_bit_identity (0 ULP) refused even with research_exception.
        let gov_exc = serde_json::json!({
            "actor": "validator@example.com",
            "reason": "Numerical policy test",
            "scope": "NUM-01",
            "approved_at": "2026-12-13T00:00:00Z",
            "allow_relaxed_numerical_policy": true
        });
        let (code_bit, out_bit, _) = run_cli(
            "bit_tamper",
            &base_cfg(Some(&bit_toml), Some(gov_exc.clone())),
        );
        assert_eq!(code_bit, Some(1), "{out_bit}");
        assert!(out_bit.contains("golden_bit_identity"), "{out_bit}");

        // 5. Ungoverned tolerance relaxation refused at preflight (exit 1).
        let (code_unauth, out_unauth, _) =
            run_cli("relax_unauth", &base_cfg(Some(&relax_toml), None));
        assert_eq!(code_unauth, Some(1), "{out_unauth}");
        assert!(out_unauth.contains("relaxation"), "{out_unauth}");

        // 6. Governed tolerance relaxation -> ResearchOnly + NUM-01 failed + relaxed_metrics recorded.
        let (code_rel, out_rel, _) =
            run_cli("relax_gov", &base_cfg(Some(&relax_toml), Some(gov_exc)));
        assert_eq!(code_rel, Some(0), "{out_rel}");
        let man_rel = load_man(&out_rel);
        assert_eq!(man_rel["publication_status"], "research_only");
        assert_eq!(
            man_rel["numerical_policy"]["relaxed_metrics"],
            serde_json::json!(["statutory_reserve"])
        );
        let num01_state = man_rel["control_report"]["evaluations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["control_id"] == "NUM-01")
            .unwrap()["outcome"]["state"]
            .as_str();
        assert_eq!(num01_state, Some("failed"));
    }

    #[test]
    fn population_reconciliation_cli_e2e_passing_seq_par_equivalence_and_inspect() {
        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let data_dir = root.join("data");
        let tmp = tempfile::tempdir().expect("tempdir");

        let csv_path = tmp.path().join("pop_contracts.csv");
        let mut csv = String::from(
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n",
        );
        // > 64 policies so `parallel: true` exercises multi-chunk Rayon stepping vs sequential.
        for i in 1..=70u32 {
            csv.push_str(&format!(
                "{i:03},ul_standard,{},M,NS,100000,2400,2026-01-01\n",
                35 + (i % 15)
            ));
        }
        std::fs::write(&csv_path, csv).unwrap();

        let load_man = |stdout: &str| -> serde_json::Value {
            let done = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "run_completed")
                .unwrap();
            serde_json::from_str(
                &std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap()
        };

        let mut manifests = Vec::new();
        let mut seq_out_dir = PathBuf::new();
        for parallel in [false, true] {
            let label = if parallel { "par" } else { "seq" };
            let cfg_path = tmp.path().join(format!("{label}.json"));
            let out_dir = tmp.path().join(format!("out_{label}"));
            if !parallel {
                seq_out_dir = out_dir.clone();
            }
            let cfg = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path,
                "projection_months": 3,
                "parallel": parallel,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            });
            std::fs::write(&cfg_path, serde_json::to_string(&cfg).unwrap()).unwrap();
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("rips-engine run");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{label} run failed: {stdout}");
            let man = load_man(&stdout);
            assert_eq!(man["publication_status"], "eligible");
            assert_eq!(man["control_report"]["catalog_version"], "2026.12.19");
            assert_eq!(man["control_report"]["summary"]["total_due"], 61);
            for cid in ["POP-01", "POP-02", "POP-03", "AV-01", "AV-02", "AV-03"] {
                let st = man["control_report"]["evaluations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["control_id"] == cid)
                    .unwrap()["outcome"]["state"]
                    .as_str();
                assert_eq!(st, Some("passed"), "{cid} failed: {man}");
            }
            for cid in ["REF-01", "REF-02", "REF-03", "EQV-01", "EQV-02", "EQV-03"] {
                let st = man["control_report"]["evaluations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["control_id"] == cid)
                    .unwrap()["outcome"]["state"]
                    .as_str();
                assert_eq!(
                    st,
                    Some("not_applicable"),
                    "{cid} should be excluded on carrier run: {man}"
                );
            }
            assert_eq!(man["population_verification"]["pop01_passed"], true);
            assert_eq!(man["population_verification"]["pop02_passed"], true);
            assert_eq!(man["population_verification"]["pop03_passed"], true);
            assert_eq!(
                man["population_verification"]["portfolio"]["policy_month_count"],
                70 * 3
            );
            assert_eq!(man["contract_value_verification"]["av01_passed"], true);
            assert_eq!(man["contract_value_verification"]["av02_passed"], true);
            assert_eq!(man["contract_value_verification"]["av03_passed"], true);
            assert_eq!(
                man["contract_value_verification"]["policy_month_count"],
                70 * 3
            );
            manifests.push(man);
        }
        assert_eq!(
            manifests[0]["population_verification"]["cohort_bias"]["percentiles_omitted"], true,
            "default inline_invariants run must omit population percentiles (#790)"
        );
        assert_eq!(
            manifests[0]["population_verification"], manifests[1]["population_verification"],
            "sequential and Rayon-parallel population verification must match identically"
        );
        assert_eq!(
            manifests[0]["contract_value_verification"],
            manifests[1]["contract_value_verification"],
            "sequential and Rayon-parallel contract-value verification must match identically"
        );

        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                seq_out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        assert_eq!(
            cat["runs"][0]["population_verification"]["pop01_passed"],
            true
        );
        assert_eq!(
            cat["runs"][0]["contract_value_verification"]["av01_passed"],
            true
        );

        // Multi-scenario E2E (`run-scenarios`) produces merged multi-scenario report and POP-01..03 pass.
        let scen_cfg_path = tmp.path().join("scen.json");
        let scen_out_dir = tmp.path().join("out_scen");
        let scen_cfg = serde_json::json!({
            "projection_date": "2026-01-01",
            "contract_file": csv_path,
            "projection_months": 2,
            "parallel": false,
            "products": ["ul_standard"],
            "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
        });
        std::fs::write(&scen_cfg_path, serde_json::to_string(&scen_cfg).unwrap()).unwrap();
        let scen_out = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                scen_cfg_path.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/airg-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                scen_out_dir.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("rips-engine run-scenarios");
        let scen_stdout = String::from_utf8_lossy(&scen_out.stdout);
        assert!(
            scen_out.status.success(),
            "run-scenarios failed: {scen_stdout}"
        );
        let scen_man_path = std::fs::read_dir(scen_out_dir.join("runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                let s = p.file_name().unwrap().to_string_lossy();
                s.ends_with(".json") && !s.ends_with("_scenarios.json")
            })
            .expect("run manifest in runs/");
        let scen_man: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(scen_man_path).unwrap()).unwrap();
        assert_eq!(scen_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(scen_man["control_report"]["summary"]["total_due"], 61);
        assert_eq!(
            scen_man["population_verification"]["scenarios"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(scen_man["contract_value_verification"]["av01_passed"], true);
        assert_eq!(scen_man["contract_value_verification"]["av02_passed"], true);
        assert_eq!(scen_man["contract_value_verification"]["av03_passed"], true);
        for cid in [
            "POP-01", "POP-02", "POP-03", "AV-01", "AV-02", "AV-03", "EQV-02",
        ] {
            let st = scen_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {scen_man}");
        }
        for cid in ["EQV-01", "EQV-03"] {
            let st = scen_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(
                st,
                Some("not_applicable"),
                "{cid} should be excluded on multi-scenario carrier run: {scen_man}"
            );
        }
    }

    #[test]
    fn reference_portfolio_verify_reference_cli_e2e_pass_revision_tamper_and_inspect() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");

        let read_manifest = |path: &std::path::Path| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };

        // 1. Passing v1 baseline run -> exit 0, Eligible, v2026.12.9 (31 controls), 16/16 passed.
        let v1_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-reference",
                "--portfolio-dir",
                "data/reference/portfolio/v1",
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "ref-v1-run",
            ])
            .output()
            .expect("verify-reference v1");
        let v1_stdout = String::from_utf8_lossy(&v1_out.stdout);
        assert!(v1_out.status.success(), "v1 failed: {v1_stdout}");
        let v1_man = read_manifest(&out_dir.join("runs/ref-v1-run.json"));
        assert_eq!(v1_man["publication_status"], "eligible");
        assert_eq!(v1_man["result_quality"], "completed");
        assert_eq!(v1_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(v1_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["REF-01", "REF-02", "REF-03", "NUM-01", "CTL-03"] {
            let st = v1_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {v1_man}");
        }
        for cid in [
            "AV-01", "AV-02", "AV-03", "REI-01", "REI-02", "REI-03", "RSV-01", "RSV-02", "RSV-03",
            "AST-01", "AST-02", "AST-03", "ACC-01", "ACC-02", "ACC-03",
        ] {
            let st = v1_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(
                st,
                Some("not_applicable"),
                "{cid} should be excluded on verify-reference: {v1_man}"
            );
        }
        assert_eq!(v1_man["reference_verification"]["cases_total"], 27);
        assert_eq!(v1_man["reference_verification"]["cases_passed"], 27);
        assert_eq!(v1_man["reference_verification"]["cases_failed"], 0);
        assert_eq!(
            v1_man["reference_verification"]["coverage_matrix"]["covered_cells"],
            27
        );
        assert!(
            v1_man["reference_verification"]["coverage_matrix"]
                .get("coverage_gaps")
                .is_none(),
            "expected zero omitted coverage_gaps: {v1_man}"
        );

        // 2. Approved v1 -> v2_revision_sample with --parallel -> exit 0, revision_verified = true.
        let v2_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-reference",
                "--portfolio-dir",
                "data/reference/portfolio/v2_revision_sample",
                "--prior-portfolio-dir",
                "data/reference/portfolio/v1",
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--parallel",
                "--run-id",
                "ref-v2-run",
            ])
            .output()
            .expect("verify-reference v2");
        assert!(
            v2_out.status.success(),
            "v2 failed: {}",
            String::from_utf8_lossy(&v2_out.stdout)
        );
        let v2_man = read_manifest(&out_dir.join("runs/ref-v2-run.json"));
        assert_eq!(v2_man["reference_verification"]["revision_verified"], true);
        assert_eq!(v2_man["reference_verification"]["cases_passed"], 2);

        // 3. `rips-engine inspect` forwards `reference_verification` on the RunView.
        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let v1_view = cat["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "ref-v1-run")
            .expect("ref-v1-run in inspect");
        assert_eq!(v1_view["reference_verification"]["ref01_passed"], true);
        assert_eq!(v1_view["reference_verification"]["cases_passed"], 27);

        // 4. Tampered copy of v1 -> non-zero exit + Blocked + SHA-256 mismatch recorded.
        let bad_dir = tmp.path().join("bad_v1");
        fn copy_tree(src: &std::path::Path, dst: &std::path::Path) {
            std::fs::create_dir_all(dst).unwrap();
            for e in std::fs::read_dir(src).unwrap() {
                let e = e.unwrap();
                let to = dst.join(e.file_name());
                if e.file_type().unwrap().is_dir() {
                    copy_tree(&e.path(), &to);
                } else {
                    std::fs::copy(e.path(), to).unwrap();
                }
            }
        }
        copy_tree(
            &project_root().join("data/reference/portfolio/v1"),
            &bad_dir,
        );
        let target = bad_dir.join("discounted_bond_cash_flows/ord_semiannual_coupon_bond.toml");
        std::fs::write(
            &target,
            std::fs::read_to_string(&target)
                .unwrap()
                .replace("Total bond market value", "Tampered market value"),
        )
        .unwrap();

        let bad_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-reference",
                "--portfolio-dir",
                bad_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "ref-bad-run",
            ])
            .output()
            .expect("verify-reference tampered");
        assert!(!bad_out.status.success(), "tampered portfolio must fail");
        let bad_man = read_manifest(&out_dir.join("runs/ref-bad-run.json"));
        assert_eq!(bad_man["publication_status"], "blocked");
        assert_eq!(bad_man["result_quality"], "failed");
        assert_eq!(bad_man["reference_verification"]["ref01_passed"], false);
        assert!(
            bad_man["reference_verification"]["integrity_errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str().unwrap_or("").contains("SHA-256 mismatch"))
        );
    }

    #[test]
    fn verify_equivalence_cli_inspect_and_blocked_failure() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");

        let read_manifest = |path: &std::path::Path| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };

        // 1. Passing run with cold vs. warm EngineCache check -> exit 0, Eligible, v2026.12.9 (31 controls).
        let pass_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-equivalence",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "eqv-pass-run",
            ])
            .output()
            .expect("verify-equivalence pass");
        let pass_stdout = String::from_utf8_lossy(&pass_out.stdout);
        assert!(
            pass_out.status.success(),
            "verify-equivalence failed: {pass_stdout}\n{}",
            String::from_utf8_lossy(&pass_out.stderr)
        );
        let summary: serde_json::Value =
            serde_json::from_str(pass_stdout.trim()).expect("valid stdout JSON summary");
        assert_eq!(summary["cache_verified"], true);
        assert_eq!(summary["eqv01_passed"], true);
        assert_eq!(summary["eqv02_passed"], true);
        assert_eq!(summary["eqv03_passed"], true);

        let pass_man = read_manifest(&out_dir.join("runs/eqv-pass-run.json"));
        assert_eq!(pass_man["publication_status"], "eligible");
        assert_eq!(pass_man["result_quality"], "completed");
        assert_eq!(pass_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(pass_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["EQV-01", "EQV-02", "EQV-03", "NUM-01", "CTL-03"] {
            let st = pass_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {pass_man}");
        }
        for cid in [
            "AV-01", "AV-02", "AV-03", "REI-01", "REI-02", "REI-03", "RSV-01", "RSV-02", "RSV-03",
            "AST-01", "AST-02", "AST-03", "ACC-01", "ACC-02", "ACC-03",
        ] {
            let st = pass_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(
                st,
                Some("not_applicable"),
                "{cid} should be excluded on verify-equivalence: {pass_man}"
            );
        }
        let gaps = pass_man["execution_equivalence"]["coverage_gaps"]
            .as_array()
            .expect("coverage_gaps array");
        assert!(gaps.iter().any(|g| {
            g["path"] == "gpu_wgpu_f32" && g["status"] == "not_evaluated_unavailable"
        }));
        assert!(gaps.iter().any(|g| {
            g["path"] == "remote_worker" && g["status"] == "not_evaluated_unavailable"
        }));

        // 2. `rips-engine inspect` forwards `execution_equivalence` on RunView.
        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let eqv_view = cat["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "eqv-pass-run")
            .expect("eqv-pass-run in inspect");
        assert_eq!(eqv_view["execution_equivalence"]["eqv01_passed"], true);
        assert_eq!(eqv_view["execution_equivalence"]["eqv02_passed"], true);
        assert_eq!(eqv_view["execution_equivalence"]["eqv03_passed"], true);

        // 3. Nonexistent `--data-dir` fails cold/warm cache verification -> non-zero exit + Blocked.
        let bad_dir = tmp.path().join("missing_data_dir");
        let bad_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-equivalence",
                "--data-dir",
                bad_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "eqv-bad-cache",
            ])
            .output()
            .expect("verify-equivalence bad data dir");
        assert!(!bad_out.status.success(), "missing data_dir must fail");
        let bad_man = read_manifest(&out_dir.join("runs/eqv-bad-cache.json"));
        assert_eq!(bad_man["publication_status"], "blocked");
        assert_eq!(bad_man["result_quality"], "failed");
        assert_eq!(bad_man["execution_equivalence"]["eqv01_passed"], false);
        assert_eq!(bad_man["execution_equivalence"]["eqv03_passed"], false);
        assert!(
            !bad_man["execution_equivalence"]["integrity_errors"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        // 4. Relaxed NumericalPolicy override is refused loudly with non-zero exit.
        let relax_toml = tmp.path().join("relax.toml");
        std::fs::write(
            &relax_toml,
            "[metrics.statutory_reserve.deterministic]\nabs_tol = 0.5\nrel_tol = 1e-9\n",
        )
        .unwrap();
        let relax_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-equivalence",
                "--numerical-policy-file",
                relax_toml.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "eqv-relax-run",
            ])
            .output()
            .expect("verify-equivalence relax policy");
        assert!(
            !relax_out.status.success(),
            "relaxed policy override must be refused"
        );
    }

    #[test]
    fn reinsurance_reconciliation_cli_e2e_single_multi_scenario_unceded_and_inspect() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");

        let csv_path = tmp.path().join("reins_contracts.csv");
        let mut csv = String::from(
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n",
        );
        for i in 1..=70u32 {
            csv.push_str(&format!(
                "{i:03},ul_standard,{},M,NS,100000,2400,2026-01-01\n",
                35 + (i % 15)
            ));
        }
        std::fs::write(&csv_path, csv).unwrap();

        let read_manifest_from_stdout = |stdout: &str| -> serde_json::Value {
            let done = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "run_completed")
                .unwrap_or_else(|| panic!("no run_completed in {stdout}"));
            serde_json::from_str(
                &std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap()
        };

        let make_cfg = |parallel: bool, with_reins: bool| {
            let mut v = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "parallel": parallel,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            });
            if with_reins {
                v["reinsurance_config"] = serde_json::json!("reinsurance/example.toml");
            }
            v
        };

        // 1. Single-scenario ceded runs (sequential & Rayon-parallel) -> Eligible, REI-01..03 passed, 0-diff parity.
        let mut ceded_manifests = Vec::new();
        for (label, parallel) in [("seq", false), ("par", true)] {
            let cfg_path = tmp.path().join(format!("ceded_{label}.json"));
            std::fs::write(
                &cfg_path,
                serde_json::to_string_pretty(&make_cfg(parallel, true)).unwrap(),
            )
            .unwrap();
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("rips-engine run ceded");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "ceded {label} failed: {stdout}");
            let man = read_manifest_from_stdout(&stdout);
            assert_eq!(man["publication_status"], "eligible");
            assert_eq!(man["result_quality"], "completed");
            assert_eq!(man["control_report"]["catalog_version"], "2026.12.19");
            assert_eq!(man["control_report"]["summary"]["total_due"], 61);
            for cid in ["REI-01", "REI-02", "REI-03"] {
                let st = man["control_report"]["evaluations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["control_id"] == cid)
                    .unwrap()["outcome"]["state"]
                    .as_str();
                assert_eq!(st, Some("passed"), "{cid} failed: {man}");
            }
            let rv = &man["reinsurance_verification"];
            assert_eq!(rv["rei01_passed"], true);
            assert_eq!(rv["rei02_passed"], true);
            assert_eq!(rv["rei03_passed"], true);
            assert!(rv["observations_checked"].as_u64().unwrap() > 0);
            assert!(rv["block_months_checked"].as_u64().unwrap() > 0);
            assert_eq!(rv["total_exception_count"], 0);
            ceded_manifests.push(man);
        }
        let rv_seq = &ceded_manifests[0]["reinsurance_verification"];
        let rv_par = &ceded_manifests[1]["reinsurance_verification"];
        for field in [
            "observations_checked",
            "block_months_checked",
            "multi_scenario_blocks_checked",
            "total_exception_count",
            "rei01_passed",
            "rei02_passed",
            "rei03_passed",
        ] {
            assert_eq!(rv_seq[field], rv_par[field], "mismatch in {field}");
        }
        assert_eq!(
            rv_seq["block_scopes"][0]["ceded_cash_flow_abs_sum"],
            rv_par["block_scopes"][0]["ceded_cash_flow_abs_sum"]
        );
        assert_eq!(
            rv_seq["block_scopes"][0]["net_ceded_cash_flow_sum"],
            rv_par["block_scopes"][0]["net_ceded_cash_flow_sum"]
        );
        let seq_res = rv_seq["block_scopes"][0]["abs_residual_sum"]
            .as_f64()
            .unwrap();
        let par_res = rv_par["block_scopes"][0]["abs_residual_sum"]
            .as_f64()
            .unwrap();
        assert!(
            seq_res < 1e-10 && par_res < 1e-10,
            "unexpected residual sum: seq={seq_res}, par={par_res}"
        );

        // 2. Unceded run -> REI-01..03 NotApplicable and reinsurance_verification omitted.
        let unceded_cfg_path = tmp.path().join("unceded.json");
        std::fs::write(
            &unceded_cfg_path,
            serde_json::to_string_pretty(&make_cfg(false, false)).unwrap(),
        )
        .unwrap();
        let unceded_out = Command::new(&bin)
            .args([
                "run",
                "--config",
                unceded_cfg_path.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--dry-run",
                "--write-monthly-json",
            ])
            .output()
            .expect("rips-engine run unceded");
        let unceded_stdout = String::from_utf8_lossy(&unceded_out.stdout);
        assert!(
            unceded_out.status.success(),
            "unceded failed: {unceded_stdout}"
        );
        let unceded_man = read_manifest_from_stdout(&unceded_stdout);
        assert!(unceded_man.get("reinsurance_verification").is_none());
        for cid in ["REI-01", "REI-02", "REI-03"] {
            let st = unceded_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("not_applicable"), "{cid}: {unceded_man}");
        }

        // 3. Multi-scenario `run-scenarios` with reinsurance -> multi_scenario_blocks_checked > 0, REI-01..03 passed.
        let scen_cfg_path = tmp.path().join("ceded_scen.json");
        std::fs::write(
            &scen_cfg_path,
            serde_json::to_string_pretty(&make_cfg(false, true)).unwrap(),
        )
        .unwrap();
        let scen_out = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                scen_cfg_path.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/airg-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("rips-engine run-scenarios ceded");
        let scen_stdout = String::from_utf8_lossy(&scen_out.stdout);
        assert!(
            scen_out.status.success(),
            "run-scenarios ceded failed: {scen_stdout}"
        );
        let scen_id = extract_run_id_from_stdout(&scen_stdout);
        let scen_man: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_dir.join("runs").join(format!("{scen_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(scen_man["publication_status"], "eligible");
        assert_eq!(scen_man["reinsurance_verification"]["rei01_passed"], true);
        assert_eq!(scen_man["reinsurance_verification"]["rei02_passed"], true);
        assert_eq!(scen_man["reinsurance_verification"]["rei03_passed"], true);
        assert!(
            scen_man["reinsurance_verification"]["multi_scenario_blocks_checked"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(
            scen_man["reinsurance_verification"]["total_exception_count"],
            0
        );
        for cid in ["REI-01", "REI-02", "REI-03"] {
            let st = scen_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {scen_man}");
        }

        // 4. `rips-engine inspect` forwards `reinsurance_verification` on ceded runs and omits on unceded runs.
        let ceded_id = ceded_manifests[0]["run_id"].as_str().unwrap();
        let unceded_id = unceded_man["run_id"].as_str().unwrap();
        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let runs = cat["runs"].as_array().unwrap();
        let ceded_view = runs.iter().find(|r| r["run_id"] == ceded_id).unwrap();
        assert_eq!(ceded_view["reinsurance_verification"]["rei01_passed"], true);
        assert_eq!(ceded_view["reinsurance_verification"]["rei02_passed"], true);
        assert_eq!(ceded_view["reinsurance_verification"]["rei03_passed"], true);
        let unceded_view = runs.iter().find(|r| r["run_id"] == unceded_id).unwrap();
        assert!(unceded_view.get("reinsurance_verification").is_none());
    }

    #[test]
    fn reserve_coverage_reconciliation_cli_e2e_single_multi_scenario_and_inspect() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");

        let csv_path = tmp.path().join("rsv_contracts.csv");
        let mut csv = String::from(
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n",
        );
        for i in 1..=70u32 {
            csv.push_str(&format!(
                "{i:03},ul_standard,{},M,NS,100000,2400,2026-01-01\n",
                35 + (i % 15)
            ));
        }
        std::fs::write(&csv_path, csv).unwrap();

        let read_manifest = |stdout: &str| -> serde_json::Value {
            let done = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "run_completed")
                .unwrap_or_else(|| panic!("no run_completed in {stdout}"));
            serde_json::from_str(
                &std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap()
        };

        let mut single_ids = Vec::new();
        let mut rsv_reports = Vec::new();
        for (label, parallel) in [("seq", false), ("par", true)] {
            let cfg_path = tmp.path().join(format!("rsv_{label}.json"));
            let cfg = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "parallel": parallel,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            });
            std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("rips-engine run rsv");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{label} failed: {stdout}");
            let man = read_manifest(&stdout);
            assert_eq!(man["publication_status"], "eligible");
            assert_eq!(man["control_report"]["catalog_version"], "2026.12.19");
            assert_eq!(man["control_report"]["summary"]["total_due"], 61);
            for cid in ["RSV-01", "RSV-02", "RSV-03"] {
                let st = man["control_report"]["evaluations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["control_id"] == cid)
                    .unwrap()["outcome"]["state"]
                    .as_str();
                assert_eq!(st, Some("passed"), "{cid} failed: {man}");
            }
            let rsv = &man["reserve_coverage_verification"];
            assert_eq!(rsv["rsv01_passed"], true);
            assert_eq!(rsv["rsv02_passed"], true);
            assert_eq!(rsv["rsv03_passed"], true);
            assert!(rsv["expected_units_checked"].as_u64().unwrap() > 0);
            assert!(rsv["block_bridges_checked"].as_u64().unwrap() > 0);
            assert_eq!(rsv["total_exception_count"], 0);
            single_ids.push(man["run_id"].as_str().unwrap().to_string());
            rsv_reports.push(rsv.clone());
        }
        for k in [
            "expected_units_checked",
            "produced_observations_checked",
            "block_bridges_checked",
            "total_exception_count",
        ] {
            assert_eq!(rsv_reports[0][k], rsv_reports[1][k], "seq/par mismatch {k}");
        }

        let scen_cfg = tmp.path().join("rsv_scen.json");
        std::fs::write(
            &scen_cfg,
            serde_json::to_string_pretty(&serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            }))
            .unwrap(),
        )
        .unwrap();
        let scen_out = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                scen_cfg.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/airg-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("rips-engine run-scenarios rsv");
        let scen_stdout = String::from_utf8_lossy(&scen_out.stdout);
        assert!(
            scen_out.status.success(),
            "run-scenarios failed: {scen_stdout}"
        );
        let scen_id = extract_run_id_from_stdout(&scen_stdout);
        let scen_man: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_dir.join("runs").join(format!("{scen_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(scen_man["publication_status"], "eligible");
        assert_eq!(
            scen_man["reserve_coverage_verification"]["rsv01_passed"],
            true
        );
        assert_eq!(
            scen_man["reserve_coverage_verification"]["rsv02_passed"],
            true
        );
        assert_eq!(
            scen_man["reserve_coverage_verification"]["rsv03_passed"],
            true
        );
        assert!(
            scen_man["reserve_coverage_verification"]["expected_units_checked"]
                .as_u64()
                .unwrap()
                > rsv_reports[0]["expected_units_checked"].as_u64().unwrap()
        );
        for cid in ["RSV-01", "RSV-02", "RSV-03"] {
            let st = scen_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {scen_man}");
        }

        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let runs = cat["runs"].as_array().unwrap();
        for rid in [&single_ids[0], &scen_id] {
            let view = runs.iter().find(|r| r["run_id"] == rid.as_str()).unwrap();
            assert_eq!(view["reserve_coverage_verification"]["rsv01_passed"], true);
            assert_eq!(view["reserve_coverage_verification"]["rsv02_passed"], true);
            assert_eq!(view["reserve_coverage_verification"]["rsv03_passed"], true);
        }
    }

    #[test]
    fn asset_reconciliation_cli_e2e_single_multi_scenario_and_inspect() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");

        let csv_path = tmp.path().join("ast_contracts.csv");
        let mut csv = String::from(
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n",
        );
        for i in 1..=20u32 {
            csv.push_str(&format!(
                "{i:03},ul_standard,{},M,NS,100000,2400,2026-01-01\n",
                35 + (i % 10)
            ));
        }
        std::fs::write(&csv_path, csv).unwrap();

        let read_manifest = |stdout: &str| -> serde_json::Value {
            let done = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "run_completed")
                .unwrap_or_else(|| panic!("no run_completed in {stdout}"));
            serde_json::from_str(
                &std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap()
        };

        let mut single_ids = Vec::new();
        let mut ast_reports = Vec::new();
        for (label, parallel) in [("seq", false), ("par", true)] {
            let cfg_path = tmp.path().join(format!("ast_{label}.json"));
            let cfg = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "parallel": parallel,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            });
            std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let out = Command::new(&bin)
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("rips-engine run ast");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{label} failed: {stdout}");
            let man = read_manifest(&stdout);
            assert_eq!(man["publication_status"], "eligible");
            assert_eq!(man["control_report"]["catalog_version"], "2026.12.19");
            assert_eq!(man["control_report"]["summary"]["total_due"], 61);
            for cid in ["AST-01", "AST-02", "AST-03"] {
                let st = man["control_report"]["evaluations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["control_id"] == cid)
                    .unwrap()["outcome"]["state"]
                    .as_str();
                assert_eq!(st, Some("passed"), "{cid} failed: {man}");
            }
            let av = &man["asset_verification"];
            assert_eq!(av["ast01_passed"], true);
            assert_eq!(av["ast02_passed"], true);
            assert_eq!(av["ast03_passed"], true);
            assert_eq!(av["block_months_checked"], 3);
            assert_eq!(av["total_exception_count"], 0);
            single_ids.push(man["run_id"].as_str().unwrap().to_string());
            ast_reports.push(av.clone());
        }
        assert_eq!(
            ast_reports[0], ast_reports[1],
            "seq/par AST report mismatch"
        );

        let scen_cfg = tmp.path().join("ast_scen.json");
        std::fs::write(
            &scen_cfg,
            serde_json::to_string_pretty(&serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "asset_model": "bond_portfolio",
                "reinvestment": {
                    "default": {
                        "cash_target": { "Fixed": 1000.0 },
                        "allocation": [
                            { "tenor_months": 60, "weight": 0.5 },
                            { "tenor_months": 120, "weight": 0.5 }
                        ],
                        "purchase_rating": "2",
                        "purchase_asset_class": "Corporate",
                        "minimum_cash": 1000.0
                    }
                },
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            }))
            .unwrap(),
        )
        .unwrap();
        let scen_out = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                scen_cfg.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/airg-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("rips-engine run-scenarios ast");
        let scen_stdout = String::from_utf8_lossy(&scen_out.stdout);
        assert!(
            scen_out.status.success(),
            "run-scenarios failed: {scen_stdout}"
        );
        let scen_id = extract_run_id_from_stdout(&scen_stdout);
        let scen_man: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_dir.join("runs").join(format!("{scen_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(scen_man["publication_status"], "eligible");
        assert_eq!(scen_man["asset_verification"]["ast01_passed"], true);
        assert_eq!(scen_man["asset_verification"]["ast02_passed"], true);
        assert_eq!(scen_man["asset_verification"]["ast03_passed"], true);
        assert_eq!(scen_man["asset_verification"]["block_months_checked"], 6);
        assert!(
            scen_man["asset_verification"]["holdings_checked"]
                .as_u64()
                .unwrap()
                > 0
        );
        for cid in ["AST-01", "AST-02", "AST-03"] {
            let st = scen_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {scen_man}");
        }

        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let runs = cat["runs"].as_array().unwrap();
        for rid in [&single_ids[0], &scen_id] {
            let view = runs.iter().find(|r| r["run_id"] == rid.as_str()).unwrap();
            assert_eq!(view["asset_verification"]["ast01_passed"], true);
            assert_eq!(view["asset_verification"]["ast02_passed"], true);
            assert_eq!(view["asset_verification"]["ast03_passed"], true);
        }
    }

    #[test]
    fn accounting_reconciliation_cli_e2e_single_multi_scenario_and_inspect() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");

        let csv_path = tmp.path().join("acc_contracts.csv");
        let mut csv = String::from(
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n",
        );
        for i in 1..=10u32 {
            csv.push_str(&format!(
                "{i:03},ul_standard,{},M,NS,100000,2400,2026-01-01\n",
                35 + (i % 10)
            ));
        }
        std::fs::write(&csv_path, csv).unwrap();

        let read_manifest = |stdout: &str| -> serde_json::Value {
            let done = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "run_completed")
                .unwrap_or_else(|| panic!("no run_completed in {stdout}"));
            serde_json::from_str(
                &std::fs::read_to_string(done["manifest_path"].as_str().unwrap()).unwrap(),
            )
            .unwrap()
        };

        let cfg_path = tmp.path().join("acc_single.json");
        std::fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            }))
            .unwrap(),
        )
        .unwrap();
        let out = Command::new(&bin)
            .args([
                "run",
                "--config",
                cfg_path.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--dry-run",
                "--write-monthly-json",
            ])
            .output()
            .expect("rips-engine run acc");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "single run failed: {stdout}");
        let man = read_manifest(&stdout);
        assert_eq!(man["publication_status"], "eligible");
        assert_eq!(man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(man["control_report"]["summary"]["total_due"], 61);
        let acc = &man["accounting_verification"];
        assert_eq!(acc["acc01_passed"], true);
        assert_eq!(acc["acc02_passed"], true);
        assert_eq!(acc["acc03_passed"], true);
        assert_eq!(acc["working_store_state"], "unavailable");
        assert_eq!(acc["permanent_rollup_state"], "unavailable");
        assert_eq!(acc["unbalanced_journals"], 0);
        assert!(acc["expected_postable_events"].as_u64().unwrap() > 0);
        assert_eq!(
            acc["matched_journal_groups"],
            acc["expected_postable_events"]
        );
        for cid in ["ACC-01", "ACC-02", "ACC-03"] {
            let st = man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {man}");
        }
        let single_id = man["run_id"].as_str().unwrap().to_string();

        let scen_out = Command::new(&bin)
            .args([
                "run-scenarios",
                "--config",
                cfg_path.to_str().unwrap(),
                "--scenario-dir",
                "scenarios/airg-sample",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--max-scenarios",
                "2",
            ])
            .output()
            .expect("rips-engine run-scenarios acc");
        let scen_stdout = String::from_utf8_lossy(&scen_out.stdout);
        assert!(
            scen_out.status.success(),
            "run-scenarios failed: {scen_stdout}"
        );
        let scen_id = extract_run_id_from_stdout(&scen_stdout);
        let scen_man: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(out_dir.join("runs").join(format!("{scen_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(scen_man["publication_status"], "eligible");
        assert_eq!(scen_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(scen_man["accounting_verification"]["acc01_passed"], true);
        assert_eq!(scen_man["accounting_verification"]["acc02_passed"], true);
        assert_eq!(scen_man["accounting_verification"]["acc03_passed"], true);
        assert_eq!(
            scen_man["accounting_verification"]["working_store_state"],
            "unavailable"
        );
        for cid in ["ACC-01", "ACC-02", "ACC-03"] {
            let st = scen_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {scen_man}");
        }

        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let runs = cat["runs"].as_array().unwrap();
        for rid in [&single_id, &scen_id] {
            let view = runs.iter().find(|r| r["run_id"] == rid.as_str()).unwrap();
            assert_eq!(view["accounting_verification"]["acc01_passed"], true);
            assert_eq!(view["accounting_verification"]["acc02_passed"], true);
            assert_eq!(view["accounting_verification"]["acc03_passed"], true);
        }

        // Deliberate ACC-01 suspense failure: mark UL_BASIC coi_charge unassigned so it routes to 00110190.
        let orig_map = std::fs::read_to_string(
            common::synthetic_run_root().join("config/product_mappings.toml"),
        )
        .unwrap();
        let susp_map = orig_map.replacen(
            "coi_charge = \"30417541\"",
            "coi_charge = \"unassigned\"",
            1,
        );
        assert_ne!(orig_map, susp_map);
        let susp_map_path = tmp.path().join("susp_mappings.toml");
        std::fs::write(&susp_map_path, susp_map).unwrap();
        let susp_cfg = tmp.path().join("acc_suspense.json");
        std::fs::write(
            &susp_cfg,
            serde_json::to_string_pretty(&serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "product_mappings": susp_map_path.to_str().unwrap(),
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            }))
            .unwrap(),
        )
        .unwrap();
        let bad_out = Command::new(&bin)
            .args([
                "run",
                "--config",
                susp_cfg.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--dry-run",
                "--write-monthly-json",
            ])
            .output()
            .expect("rips-engine run suspense");
        let bad_stdout = String::from_utf8_lossy(&bad_out.stdout);
        assert!(
            bad_out.status.success(),
            "suspense run failed: {bad_stdout}"
        );
        let bad_man = read_manifest(&bad_stdout);
        assert_eq!(bad_man["publication_status"], "blocked");
        assert_eq!(bad_man["accounting_verification"]["acc01_passed"], false);
        assert!(
            bad_man["accounting_verification"]["exception_counts_by_kind"]["suspense_routing"]
                .as_u64()
                .unwrap()
                >= 1
        );
        let acc01 = bad_man["control_report"]["evaluations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["control_id"] == "ACC-01")
            .unwrap()["outcome"]["state"]
            .as_str();
        assert_eq!(acc01, Some("failed"));
    }

    #[test]
    fn verify_property_cli_inspect_vacuous_missing_evidence_and_relax_policy() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let reg_dir = project_root().join("data/property/regressions/v1");
        let tmp = tempfile::TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");

        let read_manifest = |path: &std::path::Path| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };

        // 1. Passing run across all 5 contract families + v1 TOML regressions -> Eligible under v2026.12.13 (43 controls).
        let pass_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-property",
                "--seed",
                "20261215",
                "--cases-per-family",
                "6",
                "--regressions-dir",
                reg_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "prop-pass-run",
            ])
            .output()
            .expect("verify-property pass");
        let pass_stdout = String::from_utf8_lossy(&pass_out.stdout);
        assert!(
            pass_out.status.success(),
            "verify-property failed: {pass_stdout}\n{}",
            String::from_utf8_lossy(&pass_out.stderr)
        );
        let summary: serde_json::Value =
            serde_json::from_str(pass_stdout.trim()).expect("valid stdout JSON summary");
        assert_eq!(summary["total_cases_executed"], 30);
        assert_eq!(summary["total_regressions_executed"], 4);
        assert_eq!(summary["prop01_passed"], true);
        assert_eq!(summary["prop02_passed"], true);
        assert_eq!(summary["prop03_passed"], true);

        let pass_man = read_manifest(&out_dir.join("runs/prop-pass-run.json"));
        assert_eq!(pass_man["publication_status"], "eligible");
        assert_eq!(pass_man["result_quality"], "completed");
        assert_eq!(pass_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(pass_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["PROP-01", "PROP-02", "PROP-03", "NUM-01", "CTL-03"] {
            let st = pass_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {pass_man}");
        }
        for cid in ["VAL-01", "REF-01", "EQV-01", "ACC-01"] {
            let st = pass_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(
                st,
                Some("not_applicable"),
                "{cid} should be excluded on verify-property: {pass_man}"
            );
        }

        // 2. `rips-engine inspect` forwards `property_verification` on RunView.
        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let prop_view = cat["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "prop-pass-run")
            .expect("prop-pass-run in inspect");
        assert_eq!(prop_view["property_verification"]["prop01_passed"], true);
        assert_eq!(prop_view["property_verification"]["prop02_passed"], true);
        assert_eq!(prop_view["property_verification"]["prop03_passed"], true);
        assert_eq!(
            prop_view["property_verification"]["total_regressions_executed"],
            4
        );

        // 3. Vacuous coverage (`--cases-per-family 0`) marks PROP-03 NotEvaluated -> Blocked + non-zero exit.
        let vac_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-property",
                "--cases-per-family",
                "0",
                "--regressions-dir",
                reg_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "prop-vacuous-run",
            ])
            .output()
            .expect("verify-property vacuous");
        assert!(!vac_out.status.success(), "vacuous run must fail");
        let vac_man = read_manifest(&out_dir.join("runs/prop-vacuous-run.json"));
        assert_eq!(vac_man["publication_status"], "blocked");
        assert_eq!(vac_man["property_verification"]["any_vacuous"], true);
        assert_eq!(
            vac_man["property_verification"]["prop03_not_evaluated"],
            true
        );
        let prop03 = vac_man["control_report"]["evaluations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["control_id"] == "PROP-03")
            .unwrap();
        assert_eq!(prop03["outcome"]["state"], "not_evaluated");
        assert!(
            prop03["outcome"]["reason"]
                .as_str()
                .unwrap()
                .contains("vacuous_generator")
        );

        // 4. Missing regressions directory omits property_verification evidence -> PROP-01..03 NotEvaluated + Blocked.
        let bad_reg = tmp.path().join("missing_regressions");
        let missing_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-property",
                "--regressions-dir",
                bad_reg.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "prop-missing-ev",
            ])
            .output()
            .expect("verify-property missing regressions");
        assert!(!missing_out.status.success(), "missing reg dir must fail");
        let miss_man = read_manifest(&out_dir.join("runs/prop-missing-ev.json"));
        assert_eq!(miss_man["publication_status"], "blocked");
        assert!(miss_man.get("property_verification").is_none());
        assert_eq!(
            miss_man["control_report"]["summary"]["not_evaluated_required_count"],
            3
        );
        for cid in ["PROP-01", "PROP-02", "PROP-03"] {
            let st = miss_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("not_evaluated"), "{cid} should be not_evaluated");
        }

        // 5. Relaxed NumericalPolicy override is refused loudly with non-zero exit.
        let relax_toml = tmp.path().join("prop_relax.toml");
        std::fs::write(
            &relax_toml,
            "[metrics.statutory_reserve.deterministic]\nabs_tol = 0.5\nrel_tol = 1e-9\n",
        )
        .unwrap();
        let relax_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-property",
                "--numerical-policy-file",
                relax_toml.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "prop-relax-run",
            ])
            .output()
            .expect("verify-property relax policy");
        assert!(
            !relax_out.status.success(),
            "relaxed policy override must be refused"
        );
    }

    #[test]
    fn verify_metamorphic_cli_inspect_and_relax_policy() {
        let bin = engine_binary();
        let data_dir = common::synthetic_data_dir();
        let tmp = tempfile::TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");

        let read_manifest = |path: &std::path::Path| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };

        // 1. Clean `verify-metamorphic` run -> Eligible under v2026.12.16 (52 controls).
        let pass_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-metamorphic",
                "--seed",
                "20261215",
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "meta-pass-run",
            ])
            .output()
            .expect("verify-metamorphic pass");
        let pass_stdout = String::from_utf8_lossy(&pass_out.stdout);
        assert!(
            pass_out.status.success(),
            "verify-metamorphic failed: {pass_stdout}\n{}",
            String::from_utf8_lossy(&pass_out.stderr)
        );
        let summary: serde_json::Value =
            serde_json::from_str(pass_stdout.trim()).expect("valid stdout JSON summary");
        assert_eq!(summary["applicable_count"], 10);
        assert_eq!(summary["excluded_count"], 2);
        assert_eq!(summary["meta01_passed"], true);
        assert_eq!(summary["meta02_passed"], true);
        assert_eq!(summary["meta03_passed"], true);

        let pass_man = read_manifest(&out_dir.join("runs/meta-pass-run.json"));
        assert_eq!(pass_man["publication_status"], "eligible");
        assert_eq!(pass_man["result_quality"], "completed");
        assert_eq!(pass_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(pass_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["META-01", "META-02", "META-03", "NUM-01", "CTL-03"] {
            let st = pass_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(st, Some("passed"), "{cid} failed: {pass_man}");
        }
        for cid in ["VAL-01", "REF-01", "EQV-01", "ACC-01", "PROP-01"] {
            let st = pass_man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str();
            assert_eq!(
                st,
                Some("not_applicable"),
                "{cid} should be excluded on verify-metamorphic: {pass_man}"
            );
        }

        // 2. `rips-engine inspect` forwards `metamorphic_verification` on RunView.
        let insp = Command::new(&bin)
            .args([
                "inspect",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .expect("rips-engine inspect");
        assert!(insp.status.success());
        let cat: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
        let meta_view = cat["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "meta-pass-run")
            .expect("meta-pass-run in inspect");
        assert_eq!(meta_view["metamorphic_verification"]["meta01_passed"], true);
        assert_eq!(meta_view["metamorphic_verification"]["meta02_passed"], true);
        assert_eq!(meta_view["metamorphic_verification"]["meta03_passed"], true);
        assert_eq!(
            meta_view["metamorphic_verification"]["applicable_count"],
            10
        );
        assert_eq!(meta_view["metamorphic_verification"]["excluded_count"], 2);

        // 3. Relaxed NumericalPolicy override is refused loudly with non-zero exit.
        let relax_toml = tmp.path().join("meta_relax.toml");
        std::fs::write(
            &relax_toml,
            "[metrics.statutory_reserve.deterministic]\nabs_tol = 0.5\nrel_tol = 1e-9\n",
        )
        .unwrap();
        let relax_out = Command::new(&bin)
            .current_dir(project_root())
            .args([
                "verify-metamorphic",
                "--numerical-policy-file",
                relax_toml.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--run-id",
                "meta-relax-run",
            ])
            .output()
            .expect("verify-metamorphic relax policy");
        assert!(
            !relax_out.status.success(),
            "relaxed policy override must be refused"
        );
    }

    #[test]
    fn reproducible_replay_carrier_capture_and_inspect_e2e() {
        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let tmp = tempfile::TempDir::new().unwrap();
        let csv_path = tmp.path().join("contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             101,ul_standard,35,M,NS,100000,2400,2026-01-01\n\
             102,ul_standard,42,F,NS,150000,3000,2026-01-01\n",
        )
        .unwrap();
        let cfg_path = tmp.path().join("cfg.json");
        std::fs::write(
            &cfg_path,
            serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            })
            .to_string(),
        )
        .unwrap();
        let out_dir = tmp.path().join("out");
        let run_cli = |args: &[&str]| -> serde_json::Value {
            let o = Command::new(&bin).args(args).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout);
            assert!(
                o.status.success(),
                "cmd failed: {s}\nstderr={}",
                String::from_utf8_lossy(&o.stderr)
            );
            let line = s
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .expect("stdout line");
            serde_json::from_str(line).expect("json line")
        };
        let load_man = |id: &str| -> serde_json::Value {
            serde_json::from_str(
                &std::fs::read_to_string(out_dir.join(format!("runs/{id}.json"))).unwrap(),
            )
            .unwrap()
        };
        let ctrl_state = |man: &serde_json::Value, cid: &str| -> String {
            man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let (cfg_s, data_s, out_s, scen_s) = (
            cfg_path.to_str().unwrap(),
            root.join("data").to_str().unwrap().to_string(),
            out_dir.to_str().unwrap(),
            root.join("data/scenarios/airg-sample")
                .to_str()
                .unwrap()
                .to_string(),
        );

        // 1. Clean carrier `run` -> v2026.12.16, 52 controls, REP-01/02 passed, REP-03 N/A, blobs on disk.
        let done = run_cli(&[
            "run",
            "--config",
            cfg_s,
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        let orig_id = done["run_id"].as_str().unwrap().to_string();
        let orig_man = load_man(&orig_id);
        assert_eq!(orig_man["publication_status"], "eligible");
        assert_eq!(orig_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(orig_man["control_report"]["summary"]["total_due"], 61);
        assert_eq!(ctrl_state(&orig_man, "REP-01"), "passed");
        assert_eq!(ctrl_state(&orig_man, "REP-02"), "passed");
        assert_eq!(ctrl_state(&orig_man, "REP-03"), "not_applicable");
        let digest = orig_man["replay_provenance"]["bundle_digest"]
            .as_str()
            .unwrap();
        assert!(
            out_dir
                .join(format!("runs/{orig_id}.replay/bundle.json"))
                .is_file()
        );
        assert!(
            std::fs::read_dir(out_dir.join("runs/blobs"))
                .unwrap()
                .next()
                .is_some()
        );

        // 2. `inspect` forwards replay_provenance matching the manifest bundle digest.
        let insp_out = Command::new(&bin)
            .args(["inspect", "--data-dir", &data_s, "--output-dir", out_s])
            .output()
            .unwrap();
        assert!(
            insp_out.status.success(),
            "inspect failed: {}",
            String::from_utf8_lossy(&insp_out.stderr)
        );
        let insp: serde_json::Value =
            serde_json::from_slice(&insp_out.stdout).expect("inspect json");
        let insp_run = insp["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == orig_id)
            .expect("orig_id in inspect runs");
        assert_eq!(insp_run["replay_provenance"]["bundle_digest"], digest);

        // 3. Multi-scenario `run-scenarios` -> replay_provenance populated + REP-01/02 passed, REP-03 N/A.
        let sr = run_cli(&[
            "run-scenarios",
            "--config",
            cfg_s,
            "--scenario-dir",
            &scen_s,
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--max-scenarios",
            "2",
        ]);
        let scen_man = load_man(sr["run_id"].as_str().unwrap());
        assert!(
            scen_man["replay_provenance"]["bundle_digest"]
                .as_str()
                .is_some()
        );
        assert_eq!(ctrl_state(&scen_man, "REP-01"), "passed");
        assert_eq!(ctrl_state(&scen_man, "REP-02"), "passed");
        assert_eq!(ctrl_state(&scen_man, "REP-03"), "not_applicable");
    }

    #[test]
    fn reproducible_replay_verify_isolated_replay_stochastic_device_and_tamper_e2e() {
        fn copy_dir_rec(src: &std::path::Path, dst: &std::path::Path) {
            if !src.is_dir() {
                return;
            }
            std::fs::create_dir_all(dst).unwrap();
            for ent in std::fs::read_dir(src).unwrap().flatten() {
                let target = dst.join(ent.file_name());
                if ent.path().is_dir() {
                    copy_dir_rec(&ent.path(), &target);
                } else if ent.path().is_file() {
                    std::fs::copy(ent.path(), &target).unwrap();
                }
            }
        }
        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let tmp = tempfile::TempDir::new().unwrap();
        let live_data = tmp.path().join("live_root/data");
        for sub in [
            "products",
            "assumptions",
            "assumption-components",
            "projection-assumptions",
            "valuation-methods",
            "tables",
            "scenarios",
            "reinsurance",
            "blocks",
        ] {
            copy_dir_rec(&root.join("data").join(sub), &live_data.join(sub));
        }
        std::fs::create_dir_all(tmp.path().join("live_root/config")).unwrap();
        std::fs::copy(
            root.join("config/product_mappings.toml"),
            tmp.path().join("live_root/config/product_mappings.toml"),
        )
        .unwrap();

        let csv_path = tmp.path().join("contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             101,ul_standard,35,M,NS,100000,2400,2026-01-01\n\
             102,ul_standard,42,F,NS,150000,3000,2026-01-01\n",
        )
        .unwrap();
        let cfg_path = tmp.path().join("cfg.json");
        std::fs::write(
            &cfg_path,
            serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            })
            .to_string(),
        )
        .unwrap();
        let out_dir = tmp.path().join("out");
        let run_cli = |args: &[&str]| -> (bool, serde_json::Value) {
            let o = Command::new(&bin).args(args).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            let line = s
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_else(|| {
                    panic!("empty stdout (ok={}); stderr={err}", o.status.success())
                });
            let mut v: serde_json::Value = serde_json::from_str(line).expect("json line");
            if !o.status.success() && !err.trim().is_empty() {
                v["_stderr"] = serde_json::Value::String(err.into_owned());
            }
            (o.status.success(), v)
        };
        let load_man = |id: &str| -> serde_json::Value {
            serde_json::from_str(
                &std::fs::read_to_string(out_dir.join(format!("runs/{id}.json"))).unwrap(),
            )
            .unwrap()
        };
        let ctrl_state = |man: &serde_json::Value, cid: &str| -> String {
            man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let (cfg_s, live_s, out_s) = (
            cfg_path.to_str().unwrap(),
            live_data.to_str().unwrap(),
            out_dir.to_str().unwrap(),
        );
        let root_data_s = root.join("data").to_str().unwrap().to_string();
        let scen_s = root
            .join("data/scenarios/airg-sample")
            .to_str()
            .unwrap()
            .to_string();

        // 1. Clean carrier run -> snapshot original manifest + bundle, then corrupt live mortality tables.
        let (ok, done) = run_cli(&[
            "run",
            "--config",
            cfg_s,
            "--data-dir",
            live_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok);
        let orig_id = done["run_id"].as_str().unwrap().to_string();
        let orig_man_bytes = std::fs::read(out_dir.join(format!("runs/{orig_id}.json"))).unwrap();
        let orig_bundle_bytes =
            std::fs::read(out_dir.join(format!("runs/{orig_id}.replay/bundle.json"))).unwrap();

        for ent in std::fs::read_dir(live_data.join("tables/mortality"))
            .unwrap()
            .flatten()
        {
            if ent.path().is_dir() {
                for f in std::fs::read_dir(ent.path()).unwrap().flatten() {
                    if f.path().is_file() {
                        std::fs::write(f.path(), b"CORRUPTED LIVE TABLE\n").unwrap();
                    }
                }
            }
        }
        std::fs::write(
            tmp.path().join("live_root/config/product_mappings.toml"),
            b"BROKEN = true\n",
        )
        .unwrap();

        let (v_ok, v_js) = run_cli(&[
            "verify-run",
            "--run-id",
            &orig_id,
            "--output-dir",
            out_s,
            "--verify-run-id",
            "verify-clean",
        ]);
        assert!(v_ok);
        assert_eq!(v_js["outcome"], "exact_reproduction");
        let ver_man = load_man("verify-clean");
        assert_eq!(ver_man["publication_status"], "eligible");
        assert_eq!(ctrl_state(&ver_man, "REP-01"), "passed");
        assert_eq!(ctrl_state(&ver_man, "REP-02"), "passed");
        assert_eq!(ctrl_state(&ver_man, "REP-03"), "passed");

        // 2. Missing-evidence control run -> NotEvaluated -> Blocked (REQ-304.4).
        let (vo_ok, _) = run_cli(&[
            "verify-run",
            "--run-id",
            &orig_id,
            "--output-dir",
            out_s,
            "--verify-run-id",
            "verify-omit",
            "--omit-replay-evidence",
        ]);
        assert!(!vo_ok);
        let omit_man = load_man("verify-omit");
        assert_eq!(omit_man["publication_status"], "blocked");
        assert_eq!(ctrl_state(&omit_man, "REP-03"), "not_evaluated");

        // 3. Isolated replay-run still passes despite mutated live tables/config; inspect forwards replay_verification.
        let (r_ok, r_js) = run_cli(&[
            "replay-run",
            "--run-id",
            &orig_id,
            "--output-dir",
            out_s,
            "--replay-run-id",
            "replay-clean",
        ]);
        assert!(r_ok, "replay-clean failed: {r_js}");
        assert_eq!(r_js["outcome"], "exact_reproduction");
        assert_eq!(
            std::fs::read(out_dir.join(format!("runs/{orig_id}.json"))).unwrap(),
            orig_man_bytes
        );
        assert_eq!(
            std::fs::read(out_dir.join(format!("runs/{orig_id}.replay/bundle.json"))).unwrap(),
            orig_bundle_bytes
        );

        let insp_raw = Command::new(&bin)
            .args(["inspect", "--data-dir", &root_data_s, "--output-dir", out_s])
            .output()
            .unwrap();
        assert!(insp_raw.status.success());
        let insp_json: serde_json::Value = serde_json::from_slice(&insp_raw.stdout).unwrap();
        let insp_ver = insp_json["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "verify-clean")
            .unwrap();
        assert_eq!(
            insp_ver["replay_verification"]["outcome"],
            "exact_reproduction"
        );

        // 4. Hardware/device change: undisclosed -> Mismatch (Blocked); disclosed -> ApprovedEquivalence (Eligible).
        let (df_ok, df_js) = run_cli(&[
            "replay-run",
            "--run-id",
            &orig_id,
            "--output-dir",
            out_s,
            "--replay-run-id",
            "replay-dev-fail",
            "--expected-device",
            "cpu_f64",
            "--observed-device",
            "gpu_f32",
        ]);
        assert!(!df_ok);
        assert_eq!(df_js["outcome"], "mismatch");
        let df_man = load_man("replay-dev-fail");
        assert_eq!(df_man["publication_status"], "blocked");
        assert_eq!(ctrl_state(&df_man, "REP-03"), "failed");

        let (do_ok, do_js) = run_cli(&[
            "replay-run",
            "--run-id",
            &orig_id,
            "--output-dir",
            out_s,
            "--replay-run-id",
            "replay-dev-ok",
            "--expected-device",
            "cpu_f64",
            "--observed-device",
            "gpu_f32",
            "--allow-device-change",
            "--approved-by",
            "qa-lead",
            "--device-reason",
            "metal migration",
            "--equivalence-metric-id",
            "account_value",
        ]);
        assert!(do_ok, "dev-ok failed: {do_js}");
        assert_eq!(do_js["outcome"], "approved_equivalence");

        // 5. Outer multi-scenario + stochastic nested reserve isolated replay -> ExactReproduction (REQ-304.3).
        let (sr_ok, sr_js) = run_cli(&[
            "run-scenarios",
            "--config",
            cfg_s,
            "--scenario-dir",
            &scen_s,
            "--data-dir",
            &root_data_s,
            "--output-dir",
            out_s,
            "--max-scenarios",
            "2",
        ]);
        assert!(sr_ok);
        let (sc_rep_ok, sc_rep_js) = run_cli(&[
            "replay-run",
            "--run-id",
            sr_js["run_id"].as_str().unwrap(),
            "--output-dir",
            out_s,
            "--replay-run-id",
            "replay-scen",
        ]);
        assert!(sc_rep_ok, "scen-rep failed: {sc_rep_js}");
        assert_eq!(sc_rep_js["outcome"], "exact_reproduction");

        let src_pol =
            std::fs::read_to_string(root.join("data/inforce/va_benchmark_all19_policies.csv"))
                .unwrap();
        let mut pol_it = src_pol.lines();
        let pol_hdr = pol_it.next().unwrap();
        let picked_pol = pol_it
            .find(|l| l.split(',').nth(1) == Some("VAMC_DBWB"))
            .unwrap();
        let picked_pid = picked_pol.split(',').next().unwrap();
        let src_bkt =
            std::fs::read_to_string(root.join("data/inforce/va_benchmark_all19_buckets.csv"))
                .unwrap();
        let mut bkt_it = src_bkt.lines();
        let mut bkt_rows = vec![bkt_it.next().unwrap().to_string()];
        bkt_rows.extend(
            bkt_it
                .filter(|l| l.split(',').next() == Some(picked_pid))
                .map(str::to_string),
        );
        let va_pol = tmp.path().join("va_pol.csv");
        let va_bkt = tmp.path().join("va_bkt.csv");
        std::fs::write(&va_pol, format!("{pol_hdr}\n{picked_pol}\n")).unwrap();
        std::fs::write(&va_bkt, bkt_rows.join("\n") + "\n").unwrap();
        let va_cfg = tmp.path().join("va_cfg.json");
        std::fs::write(
            &va_cfg,
            serde_json::json!({
                "projection_date": "2014-06-01",
                "products": ["VAMC_DBWB"],
                "contract_file": va_pol.to_str().unwrap(),
                "buckets_file": va_bkt.to_str().unwrap(),
                "projection_months": 2,
                "asset_model": "simple",
                "parallel": false,
                "premium_factor": 0.0,
                "product_mappings": "../config/product_mappings.toml",
                "use_gpu": false,
                "inner_loop": {
                    "frequency": "monthly",
                    "bases": ["ag43_cte70"],
                    "stochastic": {
                        "scenario_template_file": "scenarios/va_rn_benchmark.toml",
                        "num_scenarios": 4,
                        "cte_level": 0.70,
                        "seed": 42
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let (va_ok, va_js) = run_cli(&[
            "run",
            "--config",
            va_cfg.to_str().unwrap(),
            "--data-dir",
            &root_data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(va_ok);
        let (va_rep_ok, va_rep_js) = run_cli(&[
            "replay-run",
            "--run-id",
            va_js["run_id"].as_str().unwrap(),
            "--output-dir",
            out_s,
            "--replay-run-id",
            "replay-va-stoch",
        ]);
        assert!(va_rep_ok, "va-rep failed: {va_rep_js}");
        assert_eq!(va_rep_js["outcome"], "exact_reproduction");

        // 6. Blob tamper -> verify-run & replay-run fail loudly with UnavailablePrerequisites (REQ-304.2).
        let bundle_val: serde_json::Value = serde_json::from_slice(&orig_bundle_bytes).unwrap();
        let target_sha = bundle_val["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|a| a["blob_sha256"].as_str().filter(|s| !s.is_empty()))
            .unwrap();
        let blob_path = out_dir.join(format!("runs/blobs/{target_sha}"));
        std::fs::write(&blob_path, b"tampered blob bytes").unwrap();

        let (bv_ok, bv_js) = run_cli(&[
            "verify-run",
            "--run-id",
            &orig_id,
            "--output-dir",
            out_s,
            "--verify-run-id",
            "verify-tamper",
        ]);
        assert!(!bv_ok);
        assert_eq!(bv_js["outcome"], "unavailable_prerequisites");
        assert!(
            bv_js["first_missing_or_changed"]["artifact_id"]
                .as_str()
                .is_some()
        );

        let (br_ok, br_js) = run_cli(&[
            "replay-run",
            "--run-id",
            &orig_id,
            "--output-dir",
            out_s,
            "--replay-run-id",
            "replay-tamper",
        ]);
        assert!(!br_ok);
        assert_eq!(br_js["outcome"], "unavailable_prerequisites");
    }

    #[test]
    fn replay_trace_unaudited_policy_matches_forward_audited_trace_byte_for_byte_e2e() {
        fn copy_dir_rec(src: &std::path::Path, dst: &std::path::Path) {
            if !src.is_dir() {
                return;
            }
            std::fs::create_dir_all(dst).unwrap();
            for ent in std::fs::read_dir(src).unwrap().flatten() {
                let target = dst.join(ent.file_name());
                if ent.path().is_dir() {
                    copy_dir_rec(&ent.path(), &target);
                } else if ent.path().is_file() {
                    std::fs::copy(ent.path(), &target).unwrap();
                }
            }
        }
        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let tmp = tempfile::TempDir::new().unwrap();
        let live_data = tmp.path().join("live_root/data");
        for sub in [
            "products",
            "assumptions",
            "assumption-components",
            "projection-assumptions",
            "valuation-methods",
            "tables",
            "reinsurance",
            "blocks",
        ] {
            copy_dir_rec(&root.join("data").join(sub), &live_data.join(sub));
        }
        std::fs::create_dir_all(tmp.path().join("live_root/config")).unwrap();
        std::fs::copy(
            root.join("config/product_mappings.toml"),
            tmp.path().join("live_root/config/product_mappings.toml"),
        )
        .unwrap();

        let csv_path = tmp.path().join("contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             101,ul_standard,35,M,NS,100000,2400,2026-01-01\n\
             102,ul_standard,42,F,NS,150000,3000,2026-01-01\n",
        )
        .unwrap();
        let unaud_cfg = tmp.path().join("unaud.json");
        let aud_cfg = tmp.path().join("aud.json");
        let base_json = |audit: Option<serde_json::Value>| {
            let mut obj = serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            });
            if let Some(a) = audit {
                obj["audit"] = a;
            }
            obj.to_string()
        };
        std::fs::write(&unaud_cfg, base_json(None)).unwrap();
        std::fs::write(
            &aud_cfg,
            base_json(Some(serde_json::json!({ "policy_ids": ["101"] }))),
        )
        .unwrap();

        let out_dir = tmp.path().join("out");
        let run_cli = |args: &[&str]| -> (bool, serde_json::Value) {
            let o = Command::new(&bin).args(args).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout);
            let line = s
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_else(|| {
                    panic!(
                        "empty stdout (ok={}); stderr={}",
                        o.status.success(),
                        String::from_utf8_lossy(&o.stderr)
                    )
                });
            (
                o.status.success(),
                serde_json::from_str(line).expect("json line"),
            )
        };
        let (live_s, out_s) = (live_data.to_str().unwrap(), out_dir.to_str().unwrap());

        // Seed both an un-audited run and a forward-audited run.
        let (ok1, js1) = run_cli(&[
            "run",
            "--config",
            unaud_cfg.to_str().unwrap(),
            "--data-dir",
            live_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok1);
        let unaud_id = js1["run_id"].as_str().unwrap().to_string();

        let (ok2, js2) = run_cli(&[
            "run",
            "--config",
            aud_cfg.to_str().unwrap(),
            "--data-dir",
            live_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok2);
        let aud_id = js2["run_id"].as_str().unwrap().to_string();

        // Corrupt live mortality tables to prove isolated replay independence.
        for ent in std::fs::read_dir(live_data.join("tables/mortality"))
            .unwrap()
            .flatten()
        {
            if ent.path().is_dir() {
                for f in std::fs::read_dir(ent.path()).unwrap().flatten() {
                    if f.path().is_file() {
                        std::fs::write(f.path(), b"CORRUPTED\n").unwrap();
                    }
                }
            }
        }

        let (t1_ok, t1_js) = run_cli(&[
            "replay-trace",
            "--run-id",
            &unaud_id,
            "--policy-id",
            "101",
            "--output-dir",
            out_s,
            "--replay-run-id",
            "rt-unaud",
        ]);
        assert!(t1_ok, "unaudited replay-trace failed: {t1_js}");
        assert_eq!(t1_js["outcome"], "exact_reproduction");
        assert!(t1_js["record_count"].as_u64().unwrap() > 0);

        let (t2_ok, t2_js) = run_cli(&[
            "replay-trace",
            "--run-id",
            &aud_id,
            "--policy-id",
            "101",
            "--output-dir",
            out_s,
            "--replay-run-id",
            "rt-aud",
        ]);
        assert!(t2_ok, "audited replay-trace failed: {t2_js}");
        assert_eq!(t1_js["trace_sha256"], t2_js["trace_sha256"]);

        let p1 = out_dir.join(format!("runs/{unaud_id}_trace/policy_101.jsonl"));
        let p2 = out_dir.join(format!("runs/{aud_id}_trace/policy_101.jsonl"));
        assert_eq!(std::fs::read(&p1).unwrap(), std::fs::read(&p2).unwrap());

        let first_with_formula = std::fs::read_to_string(&p1)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|r| r["formula"].is_string() && !r["inputs"].as_array().unwrap().is_empty())
            .expect("trace record with formula & inputs");
        assert!(first_with_formula["value"].as_f64().is_some());

        // Missing policy exits non-zero cleanly without crashing.
        let miss = Command::new(&bin)
            .args([
                "replay-trace",
                "--run-id",
                &unaud_id,
                "--policy-id",
                "999999",
                "--output-dir",
                out_s,
            ])
            .output()
            .unwrap();
        assert!(!miss.status.success());
    }

    #[test]
    fn run_comparison_cli_e2e_covers_all_req303_acceptance_scenarios() {
        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let data_dir = root.join("data");
        let data_s = data_dir.to_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let runs_dir = out_dir.join("runs");
        let out_s = out_dir.to_str().unwrap();

        let csv_path = tmp.path().join("contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             101,ul_standard,35,M,NS,100000,2400,2026-01-01\n",
        )
        .unwrap();

        let cfg_base = tmp.path().join("cfg_base.json");
        std::fs::write(
            &cfg_base,
            serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            })
            .to_string(),
        )
        .unwrap();

        let cfg_multi = tmp.path().join("cfg_multi.json");
        std::fs::write(
            &cfg_multi,
            serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 4,
                "mortality_multiplier": 1.5,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            })
            .to_string(),
        )
        .unwrap();

        let run_cli = |args: &[&str]| -> (bool, serde_json::Value) {
            let o = Command::new(&bin).args(args).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            let line = s
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_else(|| {
                    panic!("empty stdout (ok={}); stderr={err}", o.status.success())
                });
            (
                o.status.success(),
                serde_json::from_str(line).expect("json line"),
            )
        };
        let load_json = |p: std::path::PathBuf| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        };
        let ctrl_state = |man: &serde_json::Value, cid: &str| -> String {
            man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"]["state"]
                .as_str()
                .unwrap()
                .to_string()
        };

        // 1. Two real carrier runs with identical config -> v2026.12.16, 52 controls, CMP-01..03 N/A.
        let (ok1, r1) = run_cli(&[
            "run",
            "--config",
            cfg_base.to_str().unwrap(),
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok1);
        let base_id = r1["run_id"].as_str().unwrap().to_string();
        let base_man = load_json(runs_dir.join(format!("{base_id}.json")));
        assert_eq!(base_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(base_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["CMP-01", "CMP-02", "CMP-03"] {
            assert_eq!(ctrl_state(&base_man, cid), "not_applicable");
        }

        let (ok2, r2) = run_cli(&[
            "run",
            "--config",
            cfg_base.to_str().unwrap(),
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok2);
        let identical_id = r2["run_id"].as_str().unwrap().to_string();

        // Identical comparison passes Eligible and forwards through `inspect` without sidecar warnings.
        let (cmp_ok, cmp_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            &base_id,
            "--candidate-run-id",
            &identical_id,
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-identical",
        ]);
        assert!(cmp_ok, "identical compare failed: {cmp_js}");
        assert_eq!(cmp_js["classification"], "identical");
        assert_eq!(cmp_js["publication_status"], "eligible");
        assert!(runs_dir.join("cmp-identical_comparison.json").is_file());
        let cmp_man = load_json(runs_dir.join("cmp-identical.json"));
        for cid in ["CMP-01", "CMP-02", "CMP-03"] {
            assert_eq!(ctrl_state(&cmp_man, cid), "passed");
        }

        let insp_raw = Command::new(&bin)
            .args(["inspect", "--data-dir", data_s, "--output-dir", out_s])
            .output()
            .unwrap();
        assert!(insp_raw.status.success());
        let insp: serde_json::Value = serde_json::from_slice(&insp_raw.stdout).unwrap();
        let bad_warn = insp["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str())
            .find(|w| w.contains("_comparison.json") || w.contains("cmp-identical"));
        assert!(
            bad_warn.is_none(),
            "unexpected comparison warning: {bad_warn:?}"
        );
        let insp_cmp = insp["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "cmp-identical")
            .expect("cmp-identical in inspect");
        assert_eq!(insp_cmp["run_comparison"]["classification"], "identical");

        // 2. Edition-only change + equal-value policy add/remove + zero-base reserve jump.
        let mut ed_man = base_man.clone();
        ed_man["run_id"] = serde_json::json!("run-edition-only");
        ed_man["resolved_valuation_rules"] = serde_json::json!({
            "ul_standard@c1_2027": {
                "statutory": {
                    "rule_id": "stat_vm20_2027",
                    "product_id": "ul_standard",
                    "cohort_id": "c1_2027",
                    "basis": "statutory",
                    "method": "vm20_ul",
                    "edition": "2027",
                    "assumption_set": "ul_stat",
                    "business_scope": "prospective_issues",
                    "policy_count": 1
                }
            }
        });
        std::fs::write(
            runs_dir.join("run-edition-only.json"),
            serde_json::to_vec_pretty(&ed_man).unwrap(),
        )
        .unwrap();
        let mut base_ed_man = base_man.clone();
        base_ed_man["run_id"] = serde_json::json!("run-edition-base");
        base_ed_man["resolved_valuation_rules"] = serde_json::json!({
            "ul_standard@c1_2027": {
                "statutory": {
                    "rule_id": "stat_vm20_2025",
                    "product_id": "ul_standard",
                    "cohort_id": "c1_2027",
                    "basis": "statutory",
                    "method": "vm20_ul",
                    "edition": "2025",
                    "assumption_set": "ul_stat",
                    "business_scope": "prospective_issues",
                    "policy_count": 1
                }
            }
        });
        std::fs::write(
            runs_dir.join("run-edition-base.json"),
            serde_json::to_vec_pretty(&base_ed_man).unwrap(),
        )
        .unwrap();
        let mut m_base = load_json(runs_dir.join(format!("{base_id}_monthly.json")));
        let blk_key = m_base.as_object().unwrap().keys().next().unwrap().clone();
        let mut m_cand = m_base.clone();
        m_base[&blk_key][0]["total_reserves"]["tax"] = serde_json::json!(0.0);
        m_cand[&blk_key][0]["total_reserves"]["tax"] = serde_json::json!(1250.0);
        std::fs::write(
            runs_dir.join("run-edition-base_monthly.json"),
            serde_json::to_vec(&m_base).unwrap(),
        )
        .unwrap();
        std::fs::write(
            runs_dir.join("run-edition-only_monthly.json"),
            serde_json::to_vec(&m_cand).unwrap(),
        )
        .unwrap();
        std::fs::write(
            runs_dir.join("run-edition-base_policies.json"),
            serde_json::json!([
                {"policy_id": "P_OLD", "block_id": "UL_STD", "basis": "statutory", "metric_id": "statutory_reserve", "value": 50000.0}
            ])
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            runs_dir.join("run-edition-only_policies.json"),
            serde_json::json!([
                {"policy_id": "P_NEW", "block_id": "UL_STD", "basis": "statutory", "metric_id": "statutory_reserve", "value": 50000.0}
            ])
            .to_string(),
        )
        .unwrap();

        let (ed_ok, ed_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            "run-edition-base",
            "--candidate-run-id",
            "run-edition-only",
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-edition",
            "--claim-driver",
            "valuation_rule_edition",
        ]);
        assert!(ed_ok, "edition compare failed: {ed_js}");
        assert_eq!(ed_js["classification"], "single_factor_isolated");
        assert!(ed_js["affected_cohorts_count"].as_u64().unwrap() >= 1);
        assert!(ed_js["bridge_contributions_count"].as_u64().unwrap() >= 1);
        let ed_art = load_json(runs_dir.join("cmp-edition_comparison.json"));
        let pol_sum = ed_art["summaries_by_level"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["level"] == "policy")
            .unwrap();
        assert_eq!(pol_sum["added_count"], 1);
        assert_eq!(pol_sum["removed_count"], 1);
        assert_eq!(pol_sum["gross_added_value"], 50000.0);
        assert_eq!(pol_sum["gross_removed_value"], 50000.0);
        let zero_tax = ed_art["deltas"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["key"]["metric_id"] == "tax_reserve")
            .unwrap();
        assert_eq!(zero_tax["pct_change"]["kind"], "undefined_zero_base");

        // 3. Confounded edition + mortality refuses single-cause claim -> Blocked.
        let mut conf_man = ed_man.clone();
        conf_man["run_id"] = serde_json::json!("run-confounded");
        conf_man["rate_table_hashes"]["mortality/cso.csv"] = serde_json::json!("mutated_sha");
        std::fs::write(
            runs_dir.join("run-confounded.json"),
            serde_json::to_vec_pretty(&conf_man).unwrap(),
        )
        .unwrap();
        std::fs::copy(
            runs_dir.join("run-edition-only_monthly.json"),
            runs_dir.join("run-confounded_monthly.json"),
        )
        .unwrap();
        let (conf_ok, conf_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            "run-edition-base",
            "--candidate-run-id",
            "run-confounded",
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-confounded",
            "--claim-driver",
            "valuation_rule_edition",
        ]);
        assert!(!conf_ok);
        assert_eq!(conf_js["classification"], "confounded");
        assert_eq!(conf_js["publication_status"], "blocked");
        assert_eq!(
            ctrl_state(&load_json(runs_dir.join("cmp-confounded.json")), "CMP-03"),
            "failed"
        );

        // 4. Controlled one-factor --isolate-driver rerun across multi-change real run.
        let (ok3, r3) = run_cli(&[
            "run",
            "--config",
            cfg_multi.to_str().unwrap(),
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok3);
        let multi_id = r3["run_id"].as_str().unwrap().to_string();
        let (iso_ok, iso_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            &base_id,
            "--candidate-run-id",
            &multi_id,
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-isolated",
            "--isolate-driver",
            "mortality_assumption",
        ]);
        assert!(iso_ok, "isolated compare failed: {iso_js}");
        assert_eq!(iso_js["isolated_rerun_used"], true);
        assert_eq!(iso_js["classification"], "single_factor_isolated");
        assert_eq!(iso_js["publication_status"], "eligible");

        // 5. Unaligned scope blocks CMP-01; explicit --align passes; UnexplainedDivergence & omit-evidence block.
        let (ua_ok, ua_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            &base_id,
            "--candidate-run-id",
            &identical_id,
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-unaligned",
            "--baseline-scope",
            "USD:policy_id:equal:statutory",
            "--candidate-scope",
            "USD:policy_id:equal:gaap",
        ]);
        assert!(!ua_ok);
        assert_eq!(ua_js["cmp01_passed"], false);
        assert_eq!(ua_js["publication_status"], "blocked");

        let (al_ok, al_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            &base_id,
            "--candidate-run-id",
            &identical_id,
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-aligned",
            "--baseline-scope",
            "USD:policy_id:equal:statutory",
            "--candidate-scope",
            "USD:policy_id:equal:gaap",
            "--align",
            "valuation_scope:statutory:gaap:asc944:chief_actuary",
        ]);
        assert!(al_ok, "aligned compare failed: {al_js}");

        let mut unexp_man = base_man.clone();
        unexp_man["run_id"] = serde_json::json!("run-unexp");
        std::fs::write(
            runs_dir.join("run-unexp.json"),
            serde_json::to_vec_pretty(&unexp_man).unwrap(),
        )
        .unwrap();
        let mut m_unexp = load_json(runs_dir.join(format!("{base_id}_monthly.json")));
        m_unexp[&blk_key][0]["total_account_value"] = serde_json::json!(999999.0);
        std::fs::write(
            runs_dir.join("run-unexp_monthly.json"),
            serde_json::to_vec(&m_unexp).unwrap(),
        )
        .unwrap();
        let (ux_ok, ux_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            &base_id,
            "--candidate-run-id",
            "run-unexp",
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-unexp",
        ]);
        assert!(!ux_ok);
        assert_eq!(ux_js["classification"], "unexplained_divergence");
        assert_eq!(ux_js["cmp03_passed"], false);

        let (om_ok, om_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            &base_id,
            "--candidate-run-id",
            &identical_id,
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-omit",
            "--omit-comparison-evidence",
        ]);
        assert!(!om_ok);
        assert_eq!(om_js["publication_status"], "blocked");
        let om_man = load_json(runs_dir.join("cmp-omit.json"));
        for cid in ["CMP-01", "CMP-02", "CMP-03"] {
            assert_eq!(ctrl_state(&om_man, cid), "not_evaluated");
        }
    }

    #[test]
    fn reserve_movement_cli_e2e_covers_all_req302_acceptance_scenarios() {
        use std::collections::{BTreeMap, HashMap};

        use actuarial_math::common::{RunManifest, write_manifest, write_monthly_results};
        use actuarial_math::gpvad::ReserveModelTier;
        use chrono::NaiveDate;
        use insurance_core::alm::types::{
            AssetPortfolio, BlockCashFlows, MonthlyBlockResult, ParWlBlockTotals, ReserveMovement,
        };

        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let tmp = tempfile::TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");
        let runs_dir = out_dir.join("runs");
        let data_s = root.join("data").to_str().unwrap().to_string();
        let out_s = out_dir.to_str().unwrap();

        let csv_path = tmp.path().join("contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             201,ul_standard,35,M,NS,100000,2400,2026-01-01\n",
        )
        .unwrap();

        let write_cfg = |name: &str, months: u32, mort_mult: f64| {
            let p = tmp.path().join(name);
            std::fs::write(
                &p,
                serde_json::json!({
                    "projection_date": "2026-01-01",
                    "contract_file": csv_path.to_str().unwrap(),
                    "projection_months": months,
                    "mortality_multiplier": mort_mult,
                    "products": ["ul_standard"],
                    "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
                })
                .to_string(),
            )
            .unwrap();
            p
        };
        let cfg_open = write_cfg("cfg_open.json", 12, 1.0);
        let cfg_mort = write_cfg("cfg_mort.json", 12, 1.25);
        let cfg_both = write_cfg("cfg_both.json", 18, 1.25);

        let run_cli = |args: &[&str]| -> (bool, serde_json::Value) {
            let o = Command::new(&bin).args(args).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            let line = s
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_else(|| {
                    panic!("empty stdout (ok={}); stderr={err}", o.status.success())
                });
            (
                o.status.success(),
                serde_json::from_str(line).expect("json line"),
            )
        };
        let load_json = |p: std::path::PathBuf| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        };
        let ctrl_outcome = |man: &serde_json::Value, cid: &str| -> (String, String) {
            let o = &man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"];
            (
                o["state"].as_str().unwrap().to_string(),
                o["reason"].as_str().unwrap_or("").to_string(),
            )
        };

        let make_row =
            |month: u32, stat_res: f64, mv: Option<ReserveMovement>| MonthlyBlockResult {
                month,
                credited_rate: 0.04,
                earned_rate: 0.05,
                cash_flows: BlockCashFlows::default(),
                ending_asset_portfolio: AssetPortfolio {
                    cash: stat_res,
                    book_value: stat_res,
                    market_value: stat_res,
                    bonds: Vec::new(),
                    mbs: Vec::new(),
                    swaps: Vec::new(),
                    policy_loans: 0.0,
                    spread_baseline: None,
                    phny_events: Vec::new(),
                    sale_events: Vec::new(),
                    liquidation_shortfalls: Vec::new(),
                    liability_duration: None,
                    liability_key_rate: None,
                    krd_opt_events: Vec::new(),
                    allocation_source: None,
                    dynamic_events: Vec::new(),
                    liability_account_value: 0.0,
                    summary: None,
                    hedge_book: None,
                },
                total_account_value: stat_res,
                total_reserves: HashMap::from([("statutory".into(), stat_res)]),
                reserve_movements: mv
                    .map(|m| HashMap::from([("statutory".into(), m)]))
                    .unwrap_or_default(),
                total_policy_loans: 0.0,
                total_face_amount: 100_000.0,
                total_surrender_value: stat_res,
                total_guaranteed_cash_value: 0.0,
                total_side_fund: 0.0,
                total_side_fund_owed: 0.0,
                par_wl: ParWlBlockTotals::default(),
                by_product: BTreeMap::new(),
                policy_count: 1,
                total_eom_inforce: 1.0,
                realized_gains: 0.0,
                va_greeks: None,
                ul_greeks: None,
                hedge_attribution: None,
                reinsurance: None,
            };

        let write_synth = |id: &str, blocks: BTreeMap<String, Vec<MonthlyBlockResult>>| {
            let mut m = RunManifest::new_completed(
                id.into(),
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                data_s.clone(),
            );
            m.blocks_processed = blocks.len();
            write_manifest(&m, &out_dir).unwrap();
            write_monthly_results(id, &blocks, &out_dir).unwrap();
        };

        // 1. Carrier `run` has ControlCatalog v2026.12.17 (55 controls) and MOV-01..03 N/A.
        let (ok_open, r_open) = run_cli(&[
            "run",
            "--config",
            cfg_open.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok_open);
        let opening_id = r_open["run_id"].as_str().unwrap().to_string();
        let open_man = load_json(runs_dir.join(format!("{opening_id}.json")));
        assert_eq!(open_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(open_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["MOV-01", "MOV-02", "MOV-03"] {
            let (st, reason) = ctrl_outcome(&open_man, cid);
            assert_eq!(st, "not_applicable");
            assert_eq!(reason, "movement_bridge_command_only");
        }

        // 2. Clean direct roll-forward (100 - 4 + 3 + 8 = 107) + inspect clean + closing 109 breach.
        let mv_clean = Some(ReserveMovement {
            release: -4.0,
            accrual: 3.0,
            true_up: 8.0,
            fired: 1,
            carried: 0,
            carried_flat: 0,
            model_tier: ReserveModelTier::FullEngine,
        });
        write_synth(
            "rf-clean",
            BTreeMap::from([(
                "UL_STD".into(),
                vec![
                    make_row(0, 100.0, None),
                    make_row(1, 107.0, mv_clean.clone()),
                ],
            )]),
        );
        let (rf_ok, rf_js) = run_cli(&[
            "explain-movement",
            "--opening-run-id",
            "rf-clean",
            "--closing-run-id",
            "rf-clean",
            "--output-dir",
            out_s,
            "--bridge-id",
            "mov-rf-clean",
        ]);
        assert!(rf_ok, "clean roll-forward failed: {rf_js}");
        assert_eq!(rf_js["publication_status"], "eligible");
        assert_eq!(rf_js["mov01_passed"], true);
        assert_eq!(rf_js["mov02_passed"], true);
        assert_eq!(rf_js["mov03_passed"], true);
        assert!(rf_js["net_unexplained_residual"].as_f64().unwrap().abs() < 1e-9);
        assert!(runs_dir.join("mov-rf-clean_movement.json").is_file());

        let insp_raw = Command::new(&bin)
            .args(["inspect", "--data-dir", &data_s, "--output-dir", out_s])
            .output()
            .unwrap();
        assert!(insp_raw.status.success());
        let insp: serde_json::Value = serde_json::from_slice(&insp_raw.stdout).unwrap();
        let bad_warn = insp["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str())
            .find(|w| w.contains("_movement.json") || w.contains("mov-rf-clean"));
        assert!(bad_warn.is_none(), "unexpected warning: {bad_warn:?}");
        let insp_mov = insp["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "mov-rf-clean")
            .expect("mov-rf-clean in inspect");
        assert_eq!(insp_mov["reserve_movement_bridge"]["mov03_passed"], true);

        write_synth(
            "rf-breach",
            BTreeMap::from([(
                "UL_STD".into(),
                vec![make_row(0, 100.0, None), make_row(1, 109.0, mv_clean)],
            )]),
        );
        let (br_ok, br_js) = run_cli(&[
            "explain-movement",
            "--opening-run-id",
            "rf-breach",
            "--closing-run-id",
            "rf-breach",
            "--output-dir",
            out_s,
            "--bridge-id",
            "mov-rf-breach",
            "--residual-tolerance",
            "1.5",
        ]);
        assert!(!br_ok);
        assert_eq!(br_js["publication_status"], "blocked");
        assert_eq!(br_js["mov03_passed"], false);
        assert!((br_js["net_unexplained_residual"].as_f64().unwrap() - 2.0).abs() < 1e-9);
        assert_eq!(br_js["breaching_scope_count"], 1);

        // 3. Methodology-only #648 --compare-id bridge + --unmeasured driver disclosure.
        let (ok_mort, r_mort) = run_cli(&[
            "run",
            "--config",
            cfg_mort.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok_mort);
        let mort_id = r_mort["run_id"].as_str().unwrap().to_string();
        let (cmp_ok, cmp_js) = run_cli(&[
            "compare-runs",
            "--baseline-run-id",
            &opening_id,
            "--candidate-run-id",
            &mort_id,
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-mort",
            "--isolate-driver",
            "mortality_assumption",
        ]);
        assert!(cmp_ok, "cmp-mort failed: {cmp_js}");

        let (mc_ok, mc_js) = run_cli(&[
            "explain-movement",
            "--opening-run-id",
            &opening_id,
            "--closing-run-id",
            &mort_id,
            "--output-dir",
            out_s,
            "--compare-id",
            "cmp-mort",
            "--unmeasured",
            "portfolio_transfer:extract_unavailable",
            "--bridge-id",
            "mov-cmp",
        ]);
        assert!(mc_ok, "mov-cmp failed: {mc_js}");
        assert_eq!(mc_js["publication_status"], "eligible");
        assert!(mc_js["unmeasured_driver_count"].as_u64().unwrap() >= 1);
        let mc_art = load_json(runs_dir.join("mov-cmp_movement.json"));
        assert!(!mc_art["scopes"].as_array().unwrap().is_empty());

        // 4. Ordered 2-driver cumulative stepwise reruns across mortality + projection_months.
        let (ok_both, r_both) = run_cli(&[
            "run",
            "--config",
            cfg_both.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok_both);
        let both_id = r_both["run_id"].as_str().unwrap().to_string();
        let (st_ok, st_js) = run_cli(&[
            "explain-movement",
            "--opening-run-id",
            &opening_id,
            "--closing-run-id",
            &both_id,
            "--output-dir",
            out_s,
            "--step-driver",
            "mortality_assumption",
            "--step-driver",
            "projection_dates",
            "--bridge-id",
            "mov-step2",
        ]);
        assert!(st_ok, "mov-step2 failed: {st_js}");
        assert_eq!(st_js["publication_status"], "eligible");
        assert_eq!(st_js["mov01_passed"], true);
        assert_eq!(st_js["mov02_passed"], true);
        assert_eq!(st_js["mov03_passed"], true);
        let st_art = load_json(runs_dir.join("mov-step2_movement.json"));
        assert_eq!(st_art["counterfactual_steps"].as_array().unwrap().len(), 2);
        assert_eq!(st_art["opening_run_id"], opening_id);
        assert_eq!(st_art["closing_run_id"], both_id);

        // 5. Opposite block residuals (+5 / -5) cancel in net total but fail MOV-03 pre-netting.
        write_synth(
            "rf-opp",
            BTreeMap::from([
                (
                    "BLK_A".into(),
                    vec![make_row(0, 100.0, None), make_row(1, 105.0, None)],
                ),
                (
                    "BLK_B".into(),
                    vec![make_row(0, 100.0, None), make_row(1, 95.0, None)],
                ),
            ]),
        );
        let (opp_ok, opp_js) = run_cli(&[
            "explain-movement",
            "--opening-run-id",
            "rf-opp",
            "--closing-run-id",
            "rf-opp",
            "--output-dir",
            out_s,
            "--bridge-id",
            "mov-opp",
            "--residual-tolerance",
            "1.0",
        ]);
        assert!(!opp_ok);
        assert_eq!(opp_js["publication_status"], "blocked");
        assert_eq!(opp_js["mov03_passed"], false);
        assert!(opp_js["net_unexplained_residual"].as_f64().unwrap().abs() < 1e-9);
        assert!((opp_js["gross_abs_unexplained_residual"].as_f64().unwrap() - 10.0).abs() < 1e-9);
        assert_eq!(opp_js["breaching_scope_count"], 2);

        // 6. Missing reserve_movement_bridge evidence -> MOV-01..03 NotEvaluated -> Blocked.
        let (om_ok, om_js) = run_cli(&[
            "explain-movement",
            "--opening-run-id",
            "rf-clean",
            "--closing-run-id",
            "rf-clean",
            "--output-dir",
            out_s,
            "--bridge-id",
            "mov-omit",
            "--omit-movement-evidence",
        ]);
        assert!(!om_ok);
        assert_eq!(om_js["publication_status"], "blocked");
        let om_man = load_json(runs_dir.join("mov-omit.json"));
        for cid in ["MOV-01", "MOV-02", "MOV-03"] {
            assert_eq!(ctrl_outcome(&om_man, cid).0, "not_evaluated");
        }
    }

    #[test]
    fn assurance_portal_cli_e2e_covers_all_req302_acceptance_scenarios() {
        use std::collections::BTreeMap;

        use actuarial_math::common::{
            ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, NumericalPolicy,
            PublicationStatus, ReserveCoverageException, ReserveCoverageExceptionKind,
            ReserveCoverageVerificationReport, ResultQuality, RunManifest, evaluate_cohort_bias,
            write_manifest,
        };
        use chrono::NaiveDate;

        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let tmp = tempfile::TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");
        let runs_dir = out_dir.join("runs");
        let data_s = root.join("data").to_str().unwrap().to_string();
        let out_s = out_dir.to_str().unwrap();

        let csv_path = tmp.path().join("contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             301,ul_standard,35,M,NS,100000,2400,2026-01-01\n",
        )
        .unwrap();
        let cfg_path = tmp.path().join("cfg.json");
        std::fs::write(
            &cfg_path,
            serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            })
            .to_string(),
        )
        .unwrap();

        let run_cli = |args: &[&str]| -> (bool, serde_json::Value) {
            let o = Command::new(&bin).args(args).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            let line = s
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_else(|| {
                    panic!("empty stdout (ok={}); stderr={err}", o.status.success())
                });
            (
                o.status.success(),
                serde_json::from_str(line).expect("json line"),
            )
        };
        let load_json = |p: std::path::PathBuf| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        };
        let ctrl_outcome = |man: &serde_json::Value, cid: &str| -> (String, String) {
            let o = &man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"];
            (
                o["state"].as_str().unwrap().to_string(),
                o["reason"].as_str().unwrap_or("").to_string(),
            )
        };

        // 1. Passing real carrier `run` -> v2026.12.19 (61 controls), AUD-01..03 N/A, export-assurance Eligible, inspect clean.
        let (ok_clean, r_clean) = run_cli(&[
            "run",
            "--config",
            cfg_path.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok_clean);
        let clean_id = r_clean["run_id"].as_str().unwrap().to_string();
        let clean_man = load_json(runs_dir.join(format!("{clean_id}.json")));
        assert_eq!(clean_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(clean_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["AUD-01", "AUD-02", "AUD-03"] {
            let (st, reason) = ctrl_outcome(&clean_man, cid);
            assert_eq!(st, "not_applicable");
            assert_eq!(reason, "assurance_export_command_only");
        }
        let (aud_ok, aud_js) = run_cli(&[
            "export-assurance",
            "--run-id",
            &clean_id,
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-clean",
        ]);
        assert!(aud_ok, "aud-clean failed: {aud_js}");
        assert_eq!(aud_js["publication_status"], "eligible");
        assert_eq!(aud_js["aud01_passed"], true);
        assert_eq!(aud_js["aud02_passed"], true);
        assert_eq!(aud_js["aud03_passed"], true);
        assert!(runs_dir.join("aud-clean_assurance.json").is_file());

        // 2. Two missing policy reserves (RSV-02) block release; 7-axis filter isolates exact policy/month/basis.
        let catalog = ControlCatalog::current();
        let mut evidence = EvidenceBag::new();
        let mut inputs = BTreeMap::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                evidence.insert(k.clone());
            }
            let inp = if def.control_id == "RSV-02" {
                ControlCheckInput::Evaluate(ControlOutcome::Failed {
                    reason: "2 missing reserves".into(),
                })
            } else {
                ControlCheckInput::Evaluate(ControlOutcome::Passed)
            };
            inputs.insert(def.control_id.clone(), inp);
        }
        let mut fail_man = RunManifest::new_completed(
            "run-rsv-fail".into(),
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            data_s.clone(),
        );
        fail_man.result_quality = Some(ResultQuality::Incomplete);
        fail_man.publication_status = Some(PublicationStatus::Blocked);
        fail_man.control_report = Some(catalog.evaluate(&inputs, &evidence));
        fail_man.reserve_coverage_verification = Some(ReserveCoverageVerificationReport {
            numerical_policy_hash: NumericalPolicy::default_policy().policy_hash,
            expected_units_checked: 20,
            produced_observations_checked: 18,
            block_bridges_checked: 2,
            basis_scopes: Vec::new(),
            cohort_bias: evaluate_cohort_bias("reserve_coverage", &[], None),
            first_differing_event: None,
            total_exception_count: 2,
            exceptions_truncated: false,
            exception_counts_by_kind: BTreeMap::new(),
            exceptions: vec![
                ReserveCoverageException {
                    scenario_id: 0,
                    block_id: "UL_STD".into(),
                    month: 4,
                    policy_id: "P101".into(),
                    basis: "statutory".into(),
                    kind: ReserveCoverageExceptionKind::MissingPolicyReserve,
                    expected: Some(12_000.0),
                    actual: Some(0.0),
                    abs_diff: Some(12_000.0),
                    reason: "missing statutory reserve P101 month 4".into(),
                },
                ReserveCoverageException {
                    scenario_id: 1,
                    block_id: "TERM_A".into(),
                    month: 9,
                    policy_id: "P202".into(),
                    basis: "gaap".into(),
                    kind: ReserveCoverageExceptionKind::MissingPolicyReserve,
                    expected: Some(8_500.0),
                    actual: Some(0.0),
                    abs_diff: Some(8_500.0),
                    reason: "missing gaap reserve P202 month 9".into(),
                },
            ],
            rsv01_passed: true,
            rsv02_passed: false,
            rsv03_passed: false,
        });
        write_manifest(&fail_man, &out_dir).unwrap();
        let fail_bytes_before = std::fs::read(runs_dir.join("run-rsv-fail.json")).unwrap();

        let (f_ok, f_js) = run_cli(&[
            "export-assurance",
            "--run-id",
            "run-rsv-fail",
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-rsv-fail",
            "--filter-control",
            "RSV-02",
            "--filter-contract",
            "P101",
            "--filter-basis",
            "statutory",
            "--filter-period",
            "4",
        ]);
        assert!(!f_ok);
        assert_eq!(f_js["publication_status"], "blocked");
        assert_eq!(f_js["target_publication_status"], "blocked");
        assert_eq!(f_js["checks_count"], 61);
        assert_eq!(f_js["affected_policy_count"], 2);
        assert_eq!(f_js["filtered_exception_count"], 1);
        assert_eq!(f_js["filtered_exceptions"][0]["policy_id"], "P101");
        assert_eq!(f_js["filtered_exceptions"][0]["period_month"], 4);

        // 3. Simulated unavailable store blocks clean pass; corrective rerun links without mutating original.
        let (un_ok, un_js) = run_cli(&[
            "export-assurance",
            "--run-id",
            &clean_id,
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-unavail",
            "--simulate-unavailable-store",
            "trace_store:clickhouse:offline",
        ]);
        assert!(!un_ok);
        assert_eq!(un_js["has_unavailable_required_store"], true);
        assert_eq!(un_js["aud03_passed"], false);
        assert_eq!(un_js["publication_status"], "blocked");

        let (lk_ok, lk_js) = run_cli(&[
            "export-assurance",
            "--run-id",
            &clean_id,
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-linked",
            "--link-original-run-id",
            "run-rsv-fail",
            "--rationale",
            "restored spot curves and reran",
        ]);
        assert!(lk_ok, "linked export failed: {lk_js}");
        assert_eq!(lk_js["corrective_links_count"], 1);
        assert_eq!(
            std::fs::read(runs_dir.join("run-rsv-fail.json")).unwrap(),
            fail_bytes_before
        );

        let insp_raw = Command::new(&bin)
            .args(["inspect", "--data-dir", &data_s, "--output-dir", out_s])
            .output()
            .unwrap();
        assert!(insp_raw.status.success());
        let insp: serde_json::Value = serde_json::from_slice(&insp_raw.stdout).unwrap();
        let bad_warn = insp["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str())
            .find(|w| w.contains("_assurance.json") || w.contains("_assurance_links.json"));
        assert!(bad_warn.is_none(), "unexpected warning: {bad_warn:?}");

        // 4. Missing evidence forces AUD-01..03 NotEvaluated -> Blocked.
        let (om_ok, om_js) = run_cli(&[
            "export-assurance",
            "--run-id",
            &clean_id,
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-omit",
            "--omit-assurance-evidence",
        ]);
        assert!(!om_ok);
        assert_eq!(om_js["publication_status"], "blocked");
        let om_man = load_json(runs_dir.join("aud-omit.json"));
        for cid in ["AUD-01", "AUD-02", "AUD-03"] {
            assert_eq!(ctrl_outcome(&om_man, cid).0, "not_evaluated");
        }
    }

    #[test]
    fn operations_governance_cli_e2e_covers_all_req302_acceptance_scenarios() {
        let bin = engine_binary();
        let root = common::synthetic_run_root();
        let tmp = tempfile::TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");
        let runs_dir = out_dir.join("runs");
        let data_s = root.join("data").to_str().unwrap().to_string();
        let out_s = out_dir.to_str().unwrap();

        let csv_path = tmp.path().join("contracts.csv");
        std::fs::write(
            &csv_path,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
             301,ul_standard,35,M,NS,100000,2400,2026-01-01\n",
        )
        .unwrap();
        let cfg_path = tmp.path().join("cfg.json");
        std::fs::write(
            &cfg_path,
            serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_file": csv_path.to_str().unwrap(),
                "projection_months": 3,
                "products": ["ul_standard"],
                "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
            })
            .to_string(),
        )
        .unwrap();

        let run_cli = |args: &[&str]| -> (bool, serde_json::Value) {
            let o = Command::new(&bin).args(args).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            let line = s
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_else(|| {
                    panic!("empty stdout (ok={}); stderr={err}", o.status.success())
                });
            (
                o.status.success(),
                serde_json::from_str(line).expect("json line"),
            )
        };
        let load_json = |p: std::path::PathBuf| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        };
        let ctrl_outcome = |man: &serde_json::Value, cid: &str| -> (String, String) {
            let o = &man["control_report"]["evaluations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["control_id"] == cid)
                .unwrap()["outcome"];
            (
                o["state"].as_str().unwrap().to_string(),
                o["reason"].as_str().unwrap_or("").to_string(),
            )
        };

        // 1. Passing real carrier `run` -> v2026.12.19 (61 controls), OPS-01..03 N/A.
        let (ok_clean, r_clean) = run_cli(&[
            "run",
            "--config",
            cfg_path.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ]);
        assert!(ok_clean);
        let clean_id = r_clean["run_id"].as_str().unwrap().to_string();
        let clean_man = load_json(runs_dir.join(format!("{clean_id}.json")));
        assert_eq!(clean_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(clean_man["control_report"]["summary"]["total_due"], 61);
        for cid in ["OPS-01", "OPS-02", "OPS-03"] {
            let (st, reason) = ctrl_outcome(&clean_man, cid);
            assert_eq!(st, "not_applicable");
            assert_eq!(reason, "operations_command_only");
        }

        // 2. Clean `verify-operations` -> 1,4 workers invariant, inline out-of-sample catch, inspect clean.
        let (ops_ok, ops_js) = run_cli(&[
            "verify-operations",
            "--ops-id",
            "ops-clean",
            "--output-dir",
            out_s,
            "--worker-counts",
            "1,4",
            "--sample-size",
            "4",
        ]);
        assert!(ops_ok, "ops-clean failed: {ops_js}");
        assert_eq!(ops_js["publication_status"], "eligible");
        assert_eq!(ops_js["ops01_passed"], true);
        assert_eq!(ops_js["ops02_passed"], true);
        assert_eq!(ops_js["ops03_passed"], true);
        assert_eq!(ops_js["worker_selection_invariant"], true);
        assert_eq!(ops_js["worker_counts_verified"], serde_json::json!([1, 4]));
        assert_eq!(ops_js["selected_sample_count"], 4);
        assert_eq!(ops_js["out_of_sample_exceptions_caught"], 1);
        assert_eq!(ops_js["evidence_gaps_count"], 0);
        assert_eq!(ops_js["benchmarks_count"], 2);
        assert!(runs_dir.join("ops-clean_operations.json").is_file());
        let ops_man = load_json(runs_dir.join("ops-clean.json"));
        assert_eq!(ops_man["control_report"]["catalog_version"], "2026.12.19");
        assert_eq!(ops_man["control_report"]["summary"]["total_due"], 61);

        let insp_raw = Command::new(&bin)
            .args(["inspect", "--data-dir", &data_s, "--output-dir", out_s])
            .output()
            .unwrap();
        assert!(insp_raw.status.success());
        let insp: serde_json::Value = serde_json::from_slice(&insp_raw.stdout).unwrap();
        let bad_warn = insp["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str())
            .find(|w| w.contains("_operations.json"));
        assert!(bad_warn.is_none(), "unexpected warning: {bad_warn:?}");
        let inspected_ops = insp["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == "ops-clean")
            .unwrap();
        assert_eq!(
            inspected_ops["operations_governance"]["ops_id"],
            "ops-clean"
        );
        assert_eq!(
            inspected_ops["operations_governance"]["worker_selection_invariant"],
            true
        );

        // 3. Omitting production-scale release benchmark blocks OPS-03 cleanly.
        let (nb_ok, nb_js) = run_cli(&[
            "verify-operations",
            "--ops-id",
            "ops-no-prod-bench",
            "--output-dir",
            out_s,
            "--omit-production-benchmark",
        ]);
        assert!(!nb_ok);
        assert_eq!(nb_js["publication_status"], "blocked");
        assert_eq!(nb_js["ops01_passed"], true);
        assert_eq!(nb_js["ops02_passed"], true);
        assert_eq!(nb_js["ops03_passed"], false);
        let nb_man = load_json(runs_dir.join("ops-no-prod-bench.json"));
        assert_eq!(ctrl_outcome(&nb_man, "OPS-03").0, "failed");

        // 4. Simulated lost evidence write + tiny byte budget block OPS-02 & OPS-03 cleanly.
        let (lw_ok, lw_js) = run_cli(&[
            "verify-operations",
            "--ops-id",
            "ops-lost-budget",
            "--output-dir",
            out_s,
            "--simulate-lost-evidence-write",
            "--max-evidence-bytes",
            "1",
        ]);
        assert!(!lw_ok);
        assert_eq!(lw_js["publication_status"], "blocked");
        assert_eq!(lw_js["ops02_passed"], false);
        assert_eq!(lw_js["ops03_passed"], false);
        assert!(lw_js["evidence_gaps_count"].as_u64().unwrap() >= 1);
        let lw_man = load_json(runs_dir.join("ops-lost-budget.json"));
        assert_eq!(ctrl_outcome(&lw_man, "OPS-02").0, "failed");
        assert_eq!(ctrl_outcome(&lw_man, "OPS-03").0, "failed");

        // 5. Omitting operations_governance_report forces OPS-01..03 NotEvaluated -> Blocked.
        let (om_ok, om_js) = run_cli(&[
            "verify-operations",
            "--ops-id",
            "ops-omit",
            "--output-dir",
            out_s,
            "--omit-operations-evidence",
        ]);
        assert!(!om_ok);
        assert_eq!(om_js["publication_status"], "blocked");
        let om_man = load_json(runs_dir.join("ops-omit.json"));
        for cid in ["OPS-01", "OPS-02", "OPS-03"] {
            assert_eq!(ctrl_outcome(&om_man, cid).0, "not_evaluated");
        }
    }

    #[test]
    fn gpu_routing_cli_e2e_manifest_and_run_completed_agree_across_projection_and_scenarios() {
        let bin = engine_binary();
        let data = common::synthetic_data_dir();
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let (ds, os) = (data.to_str().unwrap(), out_dir.to_str().unwrap());
        let c = r#""projection_date":"2026-01-01","contract_file":"contracts/contracts.csv","projection_months":1,"products":["ul_standard"]"#;
        let il = r#""inner_loop":{"frequency":"Annual","bases":["statutory"]}"#;
        let rw = r#""remote_workers":{"worker_urls":["http://127.0.0.1:9"],"local_stochastic_limit":100}"#;
        let st = r#""inner_loop":{"frequency":"Annual","bases":["statutory"],"stochastic":{"scenario_template_file":"scenarios/va_rn_benchmark.toml","num_scenarios":4,"cte_level":0.7,"seed":7}}"#;
        let dj = r#""dirsa":{"baseline_curve":"treasury_20251231","shocks":[{"label":"b","shifts":{"12":0.0}},{"label":"u","shifts":{"12":0.01}}]}"#;
        let r_ex: &[&str] = &["--dry-run", "--write-monthly-json"];
        let s_ex: &[&str] = &[
            "--scenario-dir",
            "scenarios/airg-sample",
            "--max-scenarios",
            "2",
        ];
        // After #746 holds lapse tables flat past year 30, `proj_stoch` passes
        // table validation (emitting `LapseTableTailCarryForward`) and reaches
        // the intentionally unreachable remote worker `http://127.0.0.1:9`.
        let b = serde_json::json!({"ul_standard":{"refused":{"incomplete_dispatch":1}}});
        let pop =
            Some(serde_json::json!({"bases":{"best_estimate":b,"guaranteed_gpv":b,"statutory":b}}));
        let emp = Some(serde_json::json!({"bases":{}}));
        let (j0, j1) = (format!("{{{c},{il}}}"), format!("{{{c},{il},{rw}}}"));
        let (j2, j3) = (
            format!("{{{c},{il},{rw},{dj}}}"),
            format!("{{{c},{st},{rw}}}"),
        );
        let cases = [
            ("proj_off", "run", r_ex, &j0, None),
            ("scen_off", "run-scenarios", s_ex, &j0, None),
            ("proj_emp", "run", r_ex, &j1, emp.clone()),
            ("scen_emp", "run-scenarios", s_ex, &j1, emp.clone()),
            ("dirsa_emp", "run-dirsa", &[], &j2, emp),
            ("proj_stoch", "run", r_ex, &j3, pop),
        ];
        for (nm, cmd, ex, cfg, want) in cases {
            let p = tmp.path().join(format!("{nm}.json"));
            std::fs::write(&p, cfg).unwrap();
            let ps = p.to_str().unwrap();
            let out = Command::new(&bin)
                .args([cmd, "--config", ps, "--data-dir", ds, "--output-dir", os])
                .args(ex)
                .output()
                .unwrap();
            let so = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{nm} failed: {so}");
            let ev: serde_json::Value = so
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .find(|e: &serde_json::Value| e["type"] == "run_completed")
                .unwrap();
            let rid = ev["run_id"].as_str().unwrap();
            let mp = if cmd == "run" {
                std::path::PathBuf::from(ev["manifest_path"].as_str().unwrap())
            } else {
                out_dir.join("runs").join(format!("{rid}.json"))
            };
            let mf: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(mp).unwrap()).unwrap();
            assert_eq!(mf.get("gpu_routing"), ev.get("gpu_routing"), "{nm}");
            assert_eq!(mf.get("gpu_routing"), want.as_ref(), "{nm}");
            if nm == "proj_stoch" {
                let tail_cf = mf["degradation_counts"]["LapseTableTailCarryForward"]
                    .as_u64()
                    .unwrap_or(0);
                assert!(
                    tail_cf >= 1,
                    "proj_stoch must record LapseTableTailCarryForward in manifest degradation_counts: {}",
                    mf["degradation_counts"]
                );
            }
        }
    }

    fn nested_production_shape_config(
        tmp: &std::path::Path,
        contracts: usize,
        num_scenarios: u32,
        use_gpu: bool,
        attach_cpu_hybrid: bool,
    ) -> PathBuf {
        let root = common::synthetic_run_root();
        let cfg_10k: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("data/sample_runs/bench_742_nested_gpu_10k.json"))
                .unwrap(),
        )
        .unwrap();
        let cfg_100k: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("data/sample_runs/bench_742_nested_gpu_100k.json"))
                .unwrap(),
        )
        .unwrap();
        for key in [
            "products",
            "projection_months",
            "asset_model",
            "parallel",
            "use_gpu",
            "inner_loop",
        ] {
            assert_eq!(
                cfg_10k.get(key),
                cfg_100k.get(key),
                "bench_742_nested_gpu_10k and 100k diverged on execution-critical key {key}"
            );
        }
        assert_eq!(cfg_10k["projection_months"], 360);
        assert_eq!(cfg_10k["use_gpu"], true);

        let src_csv = std::fs::read_to_string(root.join("data/contracts/contracts.csv")).unwrap();
        let subset: String = src_csv
            .lines()
            .take(contracts + 1)
            .map(|l| format!("{l}\n"))
            .collect();
        let csv_path = tmp.join(format!("contracts_{contracts}.csv"));
        std::fs::write(&csv_path, subset).unwrap();

        let mut cfg = cfg_10k;
        cfg["contract_file"] = serde_json::Value::String(csv_path.to_str().unwrap().to_string());
        cfg["use_gpu"] = serde_json::Value::Bool(use_gpu);
        cfg["inner_loop"]["stochastic"]["num_scenarios"] = serde_json::json!(num_scenarios);
        if attach_cpu_hybrid {
            // Attach HybridDispatcher with generous local capacity so LocalDispatcher
            // (with use_gpu=false) executes all batches on CPU without touching port 9.
            cfg["remote_workers"] = serde_json::json!({
                "worker_urls": ["http://127.0.0.1:9"],
                "local_stochastic_limit": 100_000,
            });
        }
        let cfg_path = tmp.join(if use_gpu {
            "nested_93_gpu.json"
        } else {
            "nested_93_cpu.json"
        });
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        cfg_path
    }

    fn run_and_assert_nested_93_routing(
        cfg_path: &std::path::Path,
        out_dir: &std::path::Path,
        expected_entry: serde_json::Value,
    ) -> serde_json::Value {
        let bin = engine_binary();
        let data = common::synthetic_data_dir();
        let out = Command::new(&bin)
            .args([
                "run",
                "--config",
                cfg_path.to_str().unwrap(),
                "--data-dir",
                data.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--dry-run",
                "--write-monthly-json",
            ])
            .output()
            .unwrap();
        let so = String::from_utf8_lossy(&out.stdout);
        let se = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "nested 93-valuation run failed (rc={:?}):\nstdout={so}\nstderr={se}",
            out.status.code()
        );
        let ev: serde_json::Value = so
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .find(|e: &serde_json::Value| e["type"] == "run_completed")
            .expect("missing run_completed event");
        assert_eq!(ev["status"], "completed");
        let mp = std::path::PathBuf::from(ev["manifest_path"].as_str().unwrap());
        let mf: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(mp).unwrap()).unwrap();
        let want = serde_json::json!({
            "bases": {
                "best_estimate": { "ul_standard": expected_entry },
                "guaranteed_gpv": { "ul_standard": expected_entry },
                "statutory": { "ul_standard": expected_entry },
            }
        });
        assert_eq!(
            ev.get("gpu_routing"),
            Some(&want),
            "RunCompleted gpu_routing mismatch: {}",
            ev["gpu_routing"]
        );
        assert_eq!(
            mf.get("gpu_routing"),
            Some(&want),
            "manifest gpu_routing mismatch: {}",
            mf["gpu_routing"]
        );
        mf
    }

    #[test]
    fn nested_production_shape_routes_all_93_valuations_without_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = nested_production_shape_config(tmp.path(), 12, 4, false, true);
        let mf = run_and_assert_nested_93_routing(
            &cfg_path,
            &tmp.path().join("out"),
            serde_json::json!({ "cpu_mirror": 31 }),
        );
        let tail_cf = mf["degradation_counts"]["LapseTableTailCarryForward"]
            .as_u64()
            .unwrap_or(0);
        assert!(
            tail_cf >= 1,
            "CPU routing gate must exercise #746 LapseTableTailCarryForward: {}",
            mf["degradation_counts"]
        );
    }

    #[cfg(feature = "gpu")]
    #[test]
    #[ignore = "requires GPU adapter or RIPS_ALLOW_SOFTWARE_GPU=1"]
    fn gpu_ci_nested_production_shape_dispatches_all_93_valuations() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = nested_production_shape_config(tmp.path(), 12, 4, true, false);
        let mf = run_and_assert_nested_93_routing(
            &cfg_path,
            &tmp.path().join("out"),
            serde_json::json!({ "dispatched": { "local": 31 } }),
        );
        assert_eq!(
            mf["gpu_dispatch"]["attached"], true,
            "gpu_ci_nested_production_shape requires a hardware GPU or RIPS_ALLOW_SOFTWARE_GPU=1 with Mesa lavapipe; manifest gpu_dispatch={}",
            mf["gpu_dispatch"]
        );
        let backend = mf["gpu_dispatch"]["backend"]
            .as_str()
            .expect("attached gpu_dispatch must record backend");
        let enabled = mf["gpu_dispatch"]["enabled_backends"]
            .as_array()
            .expect("attached gpu_dispatch must record enabled_backends array");
        assert!(
            enabled.iter().any(|v| v.as_str() == Some(backend)),
            "selected backend {backend:?} missing from enabled_backends={enabled:?}"
        );
    }

    fn copy_dir_recursive(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for ent in std::fs::read_dir(src).unwrap() {
            let ent = ent.unwrap();
            let sp = ent.path();
            let dp = dst.join(ent.file_name());
            if sp.is_dir() {
                copy_dir_recursive(&sp, &dp);
            } else {
                std::fs::copy(&sp, &dp).unwrap();
            }
        }
    }

    #[test]
    fn replay_capture_metrics_distinguish_cold_warm_and_invalidated_runs() {
        use std::io::{BufRead, BufReader, Write};

        let cfg_path = common::synthetic_data_dir().join("configs/ul_loans_block.json");
        let data_dir = common::synthetic_data_dir();
        let out_dir = tempfile::tempdir().unwrap();

        let run_once = |extra: &[&str]| -> serde_json::Value {
            let out = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    data_dir.to_str().unwrap(),
                    "--output-dir",
                    out_dir.path().to_str().unwrap(),
                ])
                .args(extra)
                .output()
                .expect("run rips-engine");
            assert!(
                out.status.success(),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|v| v["type"] == "run_completed")
                .expect("run_completed event")
        };

        // Plain --dry-run skips replay capture and omits replay_capture_metrics.
        let dry = run_once(&["--dry-run"]);
        assert!(dry.get("replay_capture_metrics").is_none());

        // Job 1 (cold blobs) writes new blobs with zero intra-bundle re-read verification
        // and pins only the narrowed dependency subset (<60 artifacts vs old 130).
        let r1 = run_once(&["--dry-run", "--write-monthly-json"]);
        assert_assurance_timing(&r1, true);
        let m1 = &r1["replay_capture_metrics"];
        assert!(m1["new_blobs_written"].as_u64().unwrap() > 0);
        assert_eq!(m1["blob_verify_reads"].as_u64().unwrap(), 0);
        assert!(
            m1["total_artifacts"].as_u64().unwrap() < 60,
            "expected narrowed artifact count < 60, got {}",
            m1["total_artifacts"]
        );
        assert_eq!(m1["dirs_walked"].as_u64().unwrap(), 0);
        assert!(
            m1["wall_ms"].as_u64().unwrap()
                <= r1["assurance_timing"]["post_march_wall_ms"]
                    .as_u64()
                    .unwrap()
        );

        // Job 2 (warm blobs) re-reads/verifies existing unique blobs instead of rewriting them.
        let r2 = run_once(&["--dry-run", "--write-monthly-json"]);
        let m2 = &r2["replay_capture_metrics"];
        assert!(m2["blob_verify_reads"].as_u64().unwrap() > 0);
        assert!(m2["blob_verify_bytes_read"].as_u64().unwrap() > 0);
        assert!(m2["new_blobs_written"].as_u64().unwrap() <= 1);
        assert_eq!(m2["dirs_walked"].as_u64().unwrap(), 0);
        assert_eq!(
            m2["bytes_read"].as_u64().unwrap(),
            m2["input_bytes_read"].as_u64().unwrap()
                + m2["blob_verify_bytes_read"].as_u64().unwrap()
        );

        // Warm serve-jobs reports cache miss -> hit -> unused edit miss (0 new blobs) ->
        // used edit miss (1 new blob) and preserves deterministic artifact lists.
        let tmp_root = tempfile::tempdir().unwrap();
        let tmp_data = tmp_root.path().join("data");
        copy_dir_recursive(
            &common::synthetic_run_root().join("config"),
            &tmp_root.path().join("config"),
        );
        for sub in [
            "tables",
            "assumptions",
            "assumption-components",
            "valuation-methods",
            "products",
            "contracts",
            "inforce",
            "configs",
            "projection-assumptions",
        ] {
            let sp = data_dir.join(sub);
            if sp.is_dir() {
                copy_dir_recursive(&sp, &tmp_data.join(sub));
            }
        }
        let warm_out = tmp_root.path().join("out");
        std::fs::create_dir_all(&warm_out).unwrap();
        let mut child = Command::new(engine_binary())
            .arg("serve-jobs")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn serve-jobs");
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready: serde_json::Value =
            serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(ready["type"], "worker_ready");

        let mut submit = |job_id: &str| -> (serde_json::Value, serde_json::Value) {
            let req = serde_json::json!({
                "command": "run",
                "config": cfg_path,
                "data_dir": tmp_data,
                "output_dir": warm_out,
                "job_id": job_id,
                "dry_run": true,
                "write_monthly_json": true,
            });
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut rc = None;
            for line in lines.by_ref() {
                let v: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
                if v["type"] == "run_completed" {
                    rc = Some(v);
                } else if v["type"] == "job_done" {
                    return (rc.expect("run_completed before job_done"), v);
                }
            }
            panic!("serve-jobs closed before job_done");
        };

        let bundle_artifacts = |run_id: &str| -> Vec<(String, String, String)> {
            let raw = std::fs::read_to_string(
                warm_out
                    .join("runs")
                    .join(format!("{run_id}.replay"))
                    .join("bundle.json"),
            )
            .expect("read bundle.json");
            let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let mut list: Vec<(String, String, String)> = v["artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| {
                    (
                        a["role"].as_str().unwrap().to_string(),
                        a["logical_path"].as_str().unwrap().to_string(),
                        a["blob_sha256"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            list.sort();
            list
        };

        let (w1, d1) = submit("j1");
        assert_eq!(d1["cache_hit"], false);
        assert_eq!(w1["replay_capture_metrics"]["static_cache_hit"], false);
        assert!(
            w1["replay_capture_metrics"]["static_discovery_files_visited"]
                .as_u64()
                .unwrap()
                > 0
        );

        let (w2, d2) = submit("j2");
        assert_eq!(d2["cache_hit"], true);
        assert_eq!(w2["replay_capture_metrics"]["static_cache_hit"], true);
        assert!(
            w2["replay_capture_metrics"]["static_discovery_bytes_read"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(
            bundle_artifacts(w1["run_id"].as_str().unwrap()),
            bundle_artifacts(w2["run_id"].as_str().unwrap()),
            "warm and cold bundles must pin identical artifacts"
        );

        let flip_same_size = |target: &std::path::Path| {
            let orig_mtime = std::fs::metadata(target).unwrap().modified().unwrap();
            let mut bytes = std::fs::read(target).unwrap();
            let pos = bytes
                .iter()
                .position(|b| matches!(b, b'0'..=b'8'))
                .expect("digit in mortality csv");
            bytes[pos] = b'9';
            std::fs::write(target, &bytes).unwrap();
            std::fs::File::options()
                .write(true)
                .open(target)
                .unwrap()
                .set_modified(orig_mtime)
                .unwrap();
        };

        // 1) Same-size edit to an unused table invalidates EngineCache but writes 0 new blobs.
        flip_same_size(&tmp_data.join("tables/mortality/1980_cso_male_alb/table.csv"));
        let (w3, d3) = submit("j3");
        assert_eq!(d3["cache_hit"], false);
        assert_eq!(w3["replay_capture_metrics"]["static_cache_hit"], false);
        assert_eq!(
            w3["replay_capture_metrics"]["new_blobs_written"]
                .as_u64()
                .unwrap(),
            0
        );

        // 2) Same-size edit to a used table invalidates EngineCache and writes exactly 1 new blob.
        flip_same_size(&tmp_data.join("tables/mortality/2024_cso/table.csv"));
        let (w4, d4) = submit("j4");
        assert_eq!(d4["cache_hit"], false);
        assert_eq!(w4["replay_capture_metrics"]["static_cache_hit"], false);
        assert_eq!(
            w4["replay_capture_metrics"]["new_blobs_written"]
                .as_u64()
                .unwrap(),
            1
        );

        drop(stdin);
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn narrowed_replay_covers_indirect_tables_components_methods_and_replays_without_original_data()
    {
        let tmp_root = tempfile::tempdir().unwrap();
        let tmp_data = tmp_root.path().join("data");
        let tmp_cfg_dir = tmp_root.path().join("config");
        copy_dir_recursive(&common::synthetic_run_root().join("config"), &tmp_cfg_dir);
        for sub in [
            "tables",
            "assumptions",
            "assumption-components",
            "valuation-methods",
            "products",
            "contracts",
            "inforce",
            "configs",
            "projection-assumptions",
        ] {
            let sp = common::synthetic_data_dir().join(sub);
            if sp.is_dir() {
                copy_dir_recursive(&sp, &tmp_data.join(sub));
            }
        }
        // Inject a component-backed bundle referencing both mortality and lapse components.
        std::fs::write(
            tmp_data.join("assumptions/use-cases/ul_comp_replay_test.toml"),
            r#"
bundle_id       = "ul_comp_replay_test"
effective_start = "2025-01-01"
[discount]
rate = 0.045
[inflation]
mode = "Flat"
rate = 0.0
[mortality]
component = "standard_mortality_2024"
[behavior.lapse.base]
component = "ul_lapse_base"
"#,
        )
        .unwrap();

        let out_dir = tmp_root.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let run_cfg_and_load_bundle = |cfg_path: &std::path::Path| -> (String, Vec<String>) {
            let out = Command::new(engine_binary())
                .args([
                    "run",
                    "--config",
                    cfg_path.to_str().unwrap(),
                    "--data-dir",
                    tmp_data.to_str().unwrap(),
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                    "--dry-run",
                    "--write-monthly-json",
                ])
                .output()
                .expect("run rips-engine");
            assert!(
                out.status.success(),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rc = String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|v| v["type"] == "run_completed")
                .expect("run_completed event");
            let run_id = rc["run_id"].as_str().unwrap().to_string();
            let raw = std::fs::read_to_string(
                out_dir
                    .join("runs")
                    .join(format!("{run_id}.replay"))
                    .join("bundle.json"),
            )
            .expect("read bundle.json");
            let b: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let paths = b["artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["logical_path"].as_str().unwrap().to_string())
                .collect();
            (run_id, paths)
        };

        // Case 1: default ul_loans_block.json excludes unrelated products/tables and includes indirect alt-min bundle.
        let (run_base, paths_base) =
            run_cfg_and_load_bundle(&tmp_data.join("configs/ul_loans_block.json"));
        for required in [
            "products/ul_standard_loan.toml",
            "valuation-methods/library.toml",
            "tables/mortality/2024_cso/set.toml",
            "tables/coi/set.toml",
            "tables/ul_standard_mmp/set.toml",
            "tables/corridor/corridor_factors.csv",
            "tables/7702/cvat_nsp_2001cso.csv",
            "tables/expense/unit_load.csv",
            "tables/lapse/lapse_simple.csv",
            "assumptions/use-cases/ul_standard_statutory_2025Q1.toml",
            "assumptions/use-cases/ul_standard_best_estimate_2025Q1.toml",
            "assumptions/use-cases/ul_standard_guaranteed_gpv_2025Q1.toml",
            "assumptions/use-cases/ul_standard_altmin_2025Q1.toml",
        ] {
            assert!(
                paths_base.iter().any(|p| p == required),
                "expected {required} in base bundle"
            );
        }
        for excluded_prefix in [
            "tables/coi_ulsg_guar/",
            "tables/mortality/1980_cso_male_alb/",
            "products/gul_lifetime.toml",
            "tables/improvement/mp_2014/",
        ] {
            assert!(
                !paths_base.iter().any(|p| p.starts_with(excluded_prefix)),
                "unexpected unrelated artifact with prefix {excluded_prefix} in base bundle"
            );
        }

        // Case 2: component-backed outer bundle pins indirect mortality + lapse components and lapse_base.csv.
        let base_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp_data.join("configs/ul_loans_block.json")).unwrap(),
        )
        .unwrap();
        let mut comp_cfg = base_cfg.clone();
        comp_cfg["outer_loop_assumption_bundle"] = serde_json::json!("ul_comp_replay_test");
        let comp_cfg_path = tmp_root.path().join("ul_comp.json");
        std::fs::write(
            &comp_cfg_path,
            serde_json::to_vec_pretty(&comp_cfg).unwrap(),
        )
        .unwrap();
        let (run_comp, paths_comp) = run_cfg_and_load_bundle(&comp_cfg_path);
        for required in [
            "assumptions/use-cases/ul_comp_replay_test.toml",
            "assumption-components/mortality/standard_2024.toml",
            "assumption-components/lapse/ul_family_base.toml",
            "tables/lapse/lapse_base.csv",
        ] {
            assert!(
                paths_comp.iter().any(|p| p == required),
                "expected indirect component dependency {required} in comp bundle"
            );
        }

        // Case 3: bundle with generational improvement scale pins indirect scale_g2 set.
        let mut scale_cfg = base_cfg;
        scale_cfg["outer_loop_assumption_bundle"] =
            serde_json::json!("va_growth_best_estimate_2025Q1");
        let scale_cfg_path = tmp_root.path().join("ul_scale.json");
        std::fs::write(
            &scale_cfg_path,
            serde_json::to_vec_pretty(&scale_cfg).unwrap(),
        )
        .unwrap();
        let (run_scale, paths_scale) = run_cfg_and_load_bundle(&scale_cfg_path);
        for required in [
            "assumptions/use-cases/va_growth_best_estimate_2025Q1.toml",
            "tables/mortality/2012_iam_basic_anb/set.toml",
            "tables/improvement/scale_g2/set.toml",
        ] {
            assert!(
                paths_scale.iter().any(|p| p == required),
                "expected indirect improvement scale dependency {required} in scale bundle"
            );
        }

        // Delete BOTH original data/ and config/ directories, then replay all three bundles.
        std::fs::remove_dir_all(&tmp_data).unwrap();
        std::fs::remove_dir_all(&tmp_cfg_dir).unwrap();
        for run_id in [run_base, run_comp, run_scale] {
            let replay = Command::new(engine_binary())
                .args([
                    "replay-run",
                    "--run-id",
                    &run_id,
                    "--output-dir",
                    out_dir.to_str().unwrap(),
                ])
                .output()
                .expect("run replay-run");
            assert!(
                replay.status.success(),
                "replay-run failed for {run_id}: stdout={} stderr={}",
                String::from_utf8_lossy(&replay.stdout),
                String::from_utf8_lossy(&replay.stderr)
            );
            let stdout_text = String::from_utf8(replay.stdout).unwrap();
            let summary: serde_json::Value = stdout_text
                .lines()
                .rev()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|v| v.get("outcome").is_some())
                .unwrap_or_else(|| {
                    panic!("missing replay summary JSON for {run_id}: {stdout_text}")
                });
            assert_eq!(
                summary["outcome"], "exact_reproduction",
                "{run_id}: {summary}"
            );
            assert_eq!(
                summary["publication_status"], "eligible",
                "{run_id}: {summary}"
            );
        }
    }

    #[test]
    fn narrowed_replay_isolates_from_cwd_and_env_valuation_methods() {
        let cfg_path = common::synthetic_data_dir().join("configs/term_block.json");
        let data_dir = common::synthetic_data_dir();
        let out_dir = tempfile::tempdir().unwrap();

        let cap = Command::new(engine_binary())
            .args([
                "run",
                "--config",
                cfg_path.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--output-dir",
                out_dir.path().to_str().unwrap(),
                "--dry-run",
                "--write-monthly-json",
            ])
            .output()
            .expect("capture term_block");
        assert!(
            cap.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&cap.stderr)
        );
        let rc = String::from_utf8(cap.stdout)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "run_completed")
            .expect("run_completed event");
        let run_id = rc["run_id"].as_str().unwrap().to_string();

        let bundle_raw = std::fs::read_to_string(
            out_dir
                .path()
                .join("runs")
                .join(format!("{run_id}.replay"))
                .join("bundle.json"),
        )
        .expect("read bundle.json");
        let bundle: serde_json::Value = serde_json::from_str(&bundle_raw).unwrap();
        assert!(
            !bundle["artifacts"].as_array().unwrap().iter().any(|a| {
                a["logical_path"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("valuation-methods/")
            }),
            "term_block bundle should contain zero valuation-methods artifacts"
        );

        let hostile_cwd = tempfile::tempdir().unwrap();
        let cwd_methods = hostile_cwd.path().join("data/valuation-methods");
        std::fs::create_dir_all(&cwd_methods).unwrap();
        std::fs::write(cwd_methods.join("broken.toml"), "broken = [").unwrap();

        let hostile_env_dir = tempfile::tempdir().unwrap();
        std::fs::write(hostile_env_dir.path().join("broken.toml"), "broken = [").unwrap();

        for set_env in [false, true] {
            let mut cmd = Command::new(engine_binary());
            cmd.current_dir(hostile_cwd.path()).args([
                "replay-run",
                "--run-id",
                &run_id,
                "--output-dir",
                out_dir.path().to_str().unwrap(),
            ]);
            if set_env {
                cmd.env("RIPS_METHODS_DIR", hostile_env_dir.path());
            } else {
                cmd.env_remove("RIPS_METHODS_DIR");
            }
            let replay = cmd.output().expect("run replay-run");
            assert!(
                replay.status.success(),
                "set_env={set_env}: stdout={} stderr={}",
                String::from_utf8_lossy(&replay.stdout),
                String::from_utf8_lossy(&replay.stderr)
            );
            let stdout_text = String::from_utf8(replay.stdout).unwrap();
            let summary: serde_json::Value = stdout_text
                .lines()
                .rev()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|v| v.get("outcome").is_some())
                .unwrap_or_else(|| {
                    panic!("missing replay summary JSON (set_env={set_env}): {stdout_text}")
                });
            assert_eq!(summary["outcome"], "exact_reproduction");
            assert_eq!(summary["publication_status"], "eligible");
        }
    }
}
