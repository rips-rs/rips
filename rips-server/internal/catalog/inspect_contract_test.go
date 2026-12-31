package catalog

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

func repoRootForCatalogTests() string {
	_, thisFile, _, _ := runtime.Caller(0)
	return filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
}

func findRipsEngineBinary(t *testing.T) string {
	t.Helper()
	bin, err := engine.FindCompiledBinary(repoRootForCatalogTests())
	if err != nil {
		t.Fatalf("find rips-engine: %v", err)
	}
	return bin
}

func copyDirForCatalog(t *testing.T, src, dst string) {
	t.Helper()
	if err := os.MkdirAll(dst, 0o755); err != nil {
		t.Fatalf("mkdir %s: %v", dst, err)
	}
	entries, err := os.ReadDir(src)
	if err != nil {
		t.Fatalf("readdir %s: %v", src, err)
	}
	for _, e := range entries {
		sp := filepath.Join(src, e.Name())
		dp := filepath.Join(dst, e.Name())
		if e.IsDir() {
			copyDirForCatalog(t, sp, dp)
		} else {
			b, err := os.ReadFile(sp)
			if err != nil {
				t.Fatalf("read %s: %v", sp, err)
			}
			if err := os.WriteFile(dp, b, 0o600); err != nil {
				t.Fatalf("write %s: %v", dp, err)
			}
		}
	}
}

// TestInspectContract_RealBinaryForwardsRunMapsAndBundleItems runs the real
// `rips-engine inspect` binary against a clean-room starter run root plus a
// seeded RunManifest and verifies that Go's Catalog deserializes
// `reinvestment_modes`, `phny_flags`, `scenario_based_reserves`, and bundle
// `expense_items` / `commission_items` without dropping fields (issue #486).
func TestInspectContract_RealBinaryForwardsRunMapsAndBundleItems(t *testing.T) {
	bin := findRipsEngineBinary(t)
	root := repoRootForCatalogTests()
	fixture := t.TempDir()
	dataDir := filepath.Join(fixture, "data")
	copyDirForCatalog(t, filepath.Join(root, "starter", "data"), dataDir)
	cfgDir := filepath.Join(fixture, "config")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatalf("mkdir config: %v", err)
	}
	pmBytes, err := os.ReadFile(filepath.Join(root, "starter", "config", "product_mappings.toml"))
	if err != nil {
		t.Fatalf("read starter product_mappings.toml: %v", err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "product_mappings.toml"), pmBytes, 0o600); err != nil {
		t.Fatalf("write product_mappings.toml: %v", err)
	}
	expCommBundle := `
bundle_id       = "synth_exp_comm"
effective_start = "2025-01-01"
description     = "Synthetic bundle with expenses and commissions for inspect contract test."

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "synth_mort"

[[expenses.categories]]
name       = "acquisition"
deferrable = true
account    = "unassigned"

[[expenses.categories.durations]]
from                   = 1
at_issue               = 300.0
pct_first_year_premium = 0.015

[[expenses.categories]]
name       = "maintenance"
deferrable = false
account    = "unassigned"

[[expenses.categories.durations]]
from             = 1
per_policy       = 90.0
pct_paid_premium = 0.02

[[commissions.categories]]
name       = "first_year"
deferrable = true
account    = "unassigned"

[[commissions.categories.durations]]
from                     = 1
pct_premium_up_to_target = 0.55
pct_premium_over_target  = 0.03

[[commissions.categories.durations]]
from = 2

[[commissions.categories]]
name       = "renewal"
deferrable = false
account    = "unassigned"

[[commissions.categories.durations]]
from = 1

[[commissions.categories.durations]]
from                     = 2
pct_premium_up_to_target = 0.05
pct_premium_over_target  = 0.02
`
	if err := os.WriteFile(filepath.Join(dataDir, "assumptions", "use-cases", "synth_exp_comm.toml"), []byte(expCommBundle), 0o600); err != nil {
		t.Fatalf("write synth_exp_comm.toml: %v", err)
	}
	outDir := t.TempDir()
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}

	manifestJSON := `{
		"run_id": "inspect-contract-run-1",
		"run_name": "Inspect Contract Test",
		"created_at": "2026-06-01T12:00:00Z",
		"projection_start_date": "2026-01-01",
		"data_dir": "data",
		"product_hashes": {},
		"assumption_hashes": {},
		"rate_table_hashes": {},
		"lineage_fingerprints": {},
		"status": "completed",
		"total_policies": 10,
		"successful_policies": 10,
		"failed_policies": 0,
		"total_transactions": 100,
		"blocks_processed": 1,
		"elapsed_ms": 42,
		"reinvestment_modes": {
			"UL_STD": "duration_target(7.0y)"
		},
		"phny_flags": {
			"UL_STD/HighYield@120mo": "net_spread 3.4% > 3.0%"
		},
		"scenario_based_reserves": {
			"UL_STD/calm": "report_only · 16 scenarios"
		},
		"resolved_valuation_rules": {
			"UL_STD@c1_stat_2027": {
				"statutory": {
					"rule_id": "stat_vm20_2027",
					"product_id": "UL_STD",
					"cohort_id": "c1_stat_2027",
					"basis": "statutory",
					"method": "vm20_ul",
					"edition": "2027",
					"assumption_set": "ul_stat_2027",
					"business_scope": "prospective_issues",
					"transition_election": "vm20_2027_transition=prospective_only",
					"matched_issue_date_range": "2027-01-01..=open",
					"policy_count": 4
				}
			}
		},
		"numerical_policy": {
			"policy_version": "2026.12.1",
			"base_policy_version": "2026.12.1",
			"policy_hash": "abc123",
			"metrics": {}
		},
		"population_verification": {
			"numerical_policy_hash": "abc123",
			"portfolio": {
				"scope_kind": "portfolio",
				"scope_id": "portfolio",
				"policy_month_count": 10,
				"bom_inforce_sum": 10.0,
				"entries_sum": 0.0,
				"reinstatements_sum": 0.0,
				"deaths_sum": 0.0,
				"lapses_sum": 0.0,
				"maturities_sum": 0.0,
				"other_exits_sum": 0.0,
				"adjustment_sum": 0.0,
				"expected_eom_sum": 10.0,
				"observed_eom_sum": 10.0,
				"bom_active_contracts_sum": 10,
				"terminated_contracts_sum": 0,
				"eom_active_contracts_sum": 10,
				"unauthorized_residual_abs_sum": 0.0,
				"exception_count": 0
			},
			"cohort_bias": {
				"cohort_id": "population_eom_inforce",
				"sample_size": 10,
				"max_abs_error": 0.0,
				"p50_abs_error": 0.0,
				"p95_abs_error": 0.0,
				"p99_abs_error": 0.0,
				"signed_aggregate_diff": 0.0,
				"abs_aggregate_diff": 0.0,
				"signed_aggregate_rel": 0.0,
				"mean_signed_bias": 0.0,
				"positive_count": 0,
				"negative_count": 0,
				"zero_count": 10,
				"individual_failures": 0,
				"materiality_breached": false
			},
			"contractual_settlement_count": 2,
			"total_exception_count": 0,
			"exceptions_truncated": false,
			"pop01_passed": true,
			"pop02_passed": true,
			"pop03_passed": true
		},
		"contract_value_verification": {
			"numerical_policy_hash": "abc123",
			"applicable_policies_checked": 10,
			"policy_month_count": 10,
			"cohort_bias": {
				"cohort_id": "contract_value_closing_balance",
				"sample_size": 10,
				"max_abs_error": 0.0,
				"p50_abs_error": 0.0,
				"p95_abs_error": 0.0,
				"p99_abs_error": 0.0,
				"signed_aggregate_diff": 0.0,
				"abs_aggregate_diff": 0.0,
				"signed_aggregate_rel": 0.0,
				"mean_signed_bias": 0.0,
				"positive_count": 0,
				"negative_count": 0,
				"zero_count": 10,
				"individual_failures": 0,
				"materiality_breached": false
			},
			"total_exception_count": 0,
			"exceptions_truncated": false,
			"av01_passed": true,
			"av02_passed": true,
			"av03_passed": true
		},
		"reinsurance_verification": {
			"numerical_policy_hash": "abc123",
			"observations_checked": 10,
			"block_months_checked": 12,
			"multi_scenario_blocks_checked": 1,
			"cohort_bias": {
				"cohort_id": "reinsurance_ceded_flows",
				"sample_size": 10,
				"max_abs_error": 0.0,
				"p50_abs_error": 0.0,
				"p95_abs_error": 0.0,
				"p99_abs_error": 0.0,
				"signed_aggregate_diff": 0.0,
				"abs_aggregate_diff": 0.0,
				"signed_aggregate_rel": 0.0,
				"mean_signed_bias": 0.0,
				"positive_count": 0,
				"negative_count": 0,
				"zero_count": 10,
				"individual_failures": 0,
				"materiality_breached": false
			},
			"total_exception_count": 0,
			"exceptions_truncated": false,
			"rei01_passed": true,
			"rei02_passed": true,
			"rei03_passed": true
		},
		"reserve_coverage_verification": {
			"numerical_policy_hash": "abc123",
			"expected_units_checked": 20,
			"produced_observations_checked": 20,
			"block_bridges_checked": 2,
			"cohort_bias": {
				"cohort_id": "reserve_coverage_bridge",
				"sample_size": 2,
				"max_abs_error": 0.0,
				"p50_abs_error": 0.0,
				"p95_abs_error": 0.0,
				"p99_abs_error": 0.0,
				"signed_aggregate_diff": 0.0,
				"abs_aggregate_diff": 0.0,
				"signed_aggregate_rel": 0.0,
				"mean_signed_bias": 0.0,
				"positive_count": 0,
				"negative_count": 0,
				"zero_count": 2,
				"individual_failures": 0,
				"materiality_breached": false
			},
			"total_exception_count": 0,
			"exceptions_truncated": false,
			"rsv01_passed": true,
			"rsv02_passed": true,
			"rsv03_passed": true
		},
		"asset_verification": {
			"numerical_policy_hash": "abc123",
			"holdings_checked": 6,
			"block_months_checked": 3,
			"portfolio_months_checked": 3,
			"cohort_bias": {
				"cohort_id": "asset_reconciliation_bridges",
				"sample_size": 3,
				"max_abs_error": 0.0,
				"p50_abs_error": 0.0,
				"p95_abs_error": 0.0,
				"p99_abs_error": 0.0,
				"signed_aggregate_diff": 0.0,
				"abs_aggregate_diff": 0.0,
				"signed_aggregate_rel": 0.0,
				"mean_signed_bias": 0.0,
				"positive_count": 0,
				"negative_count": 0,
				"zero_count": 3,
				"individual_failures": 0,
				"materiality_breached": false
			},
			"total_exception_count": 0,
			"exceptions_truncated": false,
			"ast01_passed": true,
			"ast02_passed": true,
			"ast03_passed": true
		},
		"accounting_verification": {
			"acc01_passed": true,
			"acc02_passed": true,
			"acc03_passed": true,
			"minor_unit_scale": 2,
			"expected_postable_events": 12,
			"expected_non_posting_events": 1,
			"matched_journal_groups": 12,
			"unbalanced_journals": 0,
			"rollforwards_checked": 6,
			"working_store_state": "unavailable",
			"working_store_reason": "offline dry-run without ClickHouse store",
			"permanent_rollup_state": "unavailable",
			"permanent_rollup_reason": "offline dry-run without PostgreSQL rollup",
			"eliminations_disclosed": 0,
			"basis_checks": [],
			"total_exception_count": 0,
			"exceptions_truncated": false,
			"exception_counts_by_kind": {},
			"exceptions": []
		},
		"reference_verification": {
			"portfolio_version": "v1",
			"manifest_hash": "ref-hash-001",
			"numerical_policy_hash": "abc123",
			"cases_total": 12,
			"cases_evaluated": 12,
			"cases_passed": 12,
			"cases_failed": 0,
			"coverage_matrix": {
				"total_cells": 27,
				"covered_cells": 12
			},
			"cohort_bias": {
				"cohort_id": "reference_portfolio_finals",
				"sample_size": 12,
				"max_abs_error": 0.0,
				"p50_abs_error": 0.0,
				"p95_abs_error": 0.0,
				"p99_abs_error": 0.0,
				"signed_aggregate_diff": 0.0,
				"abs_aggregate_diff": 0.0,
				"signed_aggregate_rel": 0.0,
				"mean_signed_bias": 0.0,
				"positive_count": 0,
				"negative_count": 0,
				"zero_count": 12,
				"individual_failures": 0,
				"materiality_breached": false
			},
			"ref01_passed": true,
			"ref02_passed": true,
			"ref03_passed": true
		},
		"execution_equivalence": {
			"numerical_policy_hash": "abc123",
			"routes": [
				{
					"route_id": "cpu_sequential",
					"requested_path": "cpu_sequential",
					"actual_path": "cpu_sequential",
					"accelerator_available": false,
					"remote_worker_available": false,
					"fallback_occurred": false,
					"precision": "f64",
					"shuffled_order": false
				},
				{
					"route_id": "cpu_rayon_shuffled_batch64",
					"requested_path": "cpu_rayon_parallel",
					"actual_path": "cpu_rayon_parallel",
					"accelerator_available": false,
					"remote_worker_available": false,
					"fallback_occurred": false,
					"precision": "f64",
					"shuffled_order": true
				}
			],
			"comparisons": [
				{
					"baseline_route_id": "cpu_sequential",
					"candidate_route_id": "cpu_rayon_shuffled_batch64",
					"mode": "bit_identical_f64",
					"coverage": {
						"baseline_count": 400,
						"candidate_count": 400,
						"matched_count": 400,
						"exact_bijection": true
					},
					"matched_evaluated": 400,
					"numeric_failures": 0,
					"fallback_refused": false,
					"passed": true,
					"cohort_bias": {
						"cohort_id": "cpu_rayon_shuffled_batch64",
						"sample_size": 400,
						"max_abs_error": 0.0,
						"p50_abs_error": 0.0,
						"p95_abs_error": 0.0,
						"p99_abs_error": 0.0,
						"signed_aggregate_diff": 0.0,
						"abs_aggregate_diff": 0.0,
						"signed_aggregate_rel": 0.0,
						"mean_signed_bias": 0.0,
						"positive_count": 0,
						"negative_count": 0,
						"zero_count": 400,
						"individual_failures": 0,
						"materiality_breached": false
					}
				}
			],
			"cohort_bias": {
				"cohort_id": "execution_equivalence_observations",
				"sample_size": 400,
				"max_abs_error": 0.0,
				"p50_abs_error": 0.0,
				"p95_abs_error": 0.0,
				"p99_abs_error": 0.0,
				"signed_aggregate_diff": 0.0,
				"abs_aggregate_diff": 0.0,
				"signed_aggregate_rel": 0.0,
				"mean_signed_bias": 0.0,
				"positive_count": 0,
				"negative_count": 0,
				"zero_count": 400,
				"individual_failures": 0,
				"materiality_breached": false
			},
			"coverage_gaps": [
				{
					"path": "gpu_wgpu_f32",
					"status": "not_evaluated_unavailable",
					"reason": "no hardware GPU adapter available on host"
				},
				{
					"path": "remote_worker",
					"status": "not_evaluated_unavailable",
					"reason": "no remote reserve worker configured"
				}
			],
			"eqv01_passed": true,
			"eqv02_passed": true,
			"eqv03_passed": true
		},
		"property_verification": {
			"seed": 20261215,
			"generator_version": "prop_v1",
			"numerical_policy_hash": "abc123",
			"cases_per_family": 6,
			"rule_specs": [],
			"family_stats": [],
			"total_cases_attempted": 30,
			"total_cases_executed": 30,
			"total_cases_discarded": 0,
			"total_regressions_executed": 4,
			"total_failures": 0,
			"any_vacuous": false,
			"prop03_not_evaluated": false,
			"prop01_passed": true,
			"prop02_passed": true,
			"prop03_passed": true
		},
		"metamorphic_verification": {
			"seed": 20261215,
			"spec_version": "meta-spec-v1.0.0",
			"numerical_policy_hash": "abc123",
			"relation_specs": [],
			"case_results": [],
			"total_cases": 12,
			"applicable_count": 10,
			"excluded_count": 2,
			"passed_count": 10,
			"failed_count": 0,
			"vacuous": false,
			"meta03_not_evaluated": false,
			"meta01_passed": true,
			"meta02_passed": true,
			"meta03_passed": true
		},
		"replay_provenance": {
			"format_version": "v1",
			"bundle_rel_path": "runs/inspect-contract-run-1.replay/bundle.json",
			"bundle_digest": "deadbeef",
			"artifact_count": 3,
			"blob_count": 3,
			"market_input_count": 2,
			"computational_artifact_count": 1,
			"random_stream_count": 1,
			"execution_settings": {
				"run_mode": "projection",
				"parallel": true,
				"asset_model": "bond_portfolio",
				"gpu_attached": false,
				"control_catalog_version": "2026.12.19",
				"control_catalog_hash": "cat123",
				"numerical_policy_version": "2026.12.1",
				"numerical_policy_hash": "abc123",
				"control_evidence_digest": "ev123"
			},
			"nested_dependencies": {
				"outer_scenario_count": 1,
				"outer_source_kind": "projection",
				"inner_mode": "none",
				"inner_scenario_count": 0,
				"common_random_numbers": false,
				"seed_derivation_formula": "none",
				"reserve_model_tier": "full_engine"
			},
			"output_summary": {
				"total_policies": 4,
				"successful_policies": 4,
				"failed_policies": 0,
				"total_transactions": 12,
				"blocks_processed": 1,
				"aggregate_checksum": "out123"
			}
		},
		"replay_verification": {
			"target_run_id": "inspect-contract-run-1",
			"mode": "integrity_only",
			"outcome": "exact_reproduction",
			"bundle_digest": "deadbeef",
			"checked_artifacts": 3,
			"verified_artifacts": 3,
			"compared_metrics": 2,
			"reconstructed_numerical_policy_hash": "abc123",
			"rep01_passed": true,
			"rep02_passed": true,
			"rep03_passed": true
		},
		"run_comparison": {
			"format_version": "v1",
			"compare_id": "inspect-contract-run-1",
			"baseline_run_id": "base-run-1",
			"candidate_run_id": "cand-run-1",
			"manifest_diff": {
				"baseline_run_id": "base-run-1",
				"candidate_run_id": "cand-run-1",
				"changed_categories": ["valuation_rule_edition"],
				"execution_path_changed": false
			},
			"isolated_rerun_used": false,
			"classification": "single_factor_isolated",
			"nonfinite_count": 0,
			"numerical_policy_hash": "abc123",
			"cmp01_passed": true,
			"cmp02_passed": true,
			"cmp03_passed": true,
			"detail": "clean single-factor edition isolation"
		},
		"reserve_movement_bridge": {
			"format_version": "v1",
			"bridge_id": "inspect-contract-run-1",
			"opening_run_id": "base-run-1",
			"closing_run_id": "cand-run-1",
			"allocation_method": "controlled_reruns",
			"interaction_convention": "sequential_stepwise",
			"comparison_population": "full_portfolio",
			"deduplicated_contribution_count": 1,
			"net_unexplained_residual": 0.0,
			"gross_abs_unexplained_residual": 0.0,
			"breaching_scope_count": 0,
			"unmeasured_driver_count": 0,
			"nonfinite_count": 0,
			"numerical_policy_hash": "abc123",
			"residual_metric_id": "statutory_reserve",
			"mov01_passed": true,
			"mov02_passed": true,
			"mov03_passed": true,
			"detail": "reconciled cleanly within tolerance"
		},
		"assurance_summary": {
			"format_version": "v1",
			"assurance_id": "inspect-contract-run-1",
			"run_id": "inspect-contract-run-1",
			"manifest_sha256": "deadbeef1234",
			"job_status": "completed",
			"result_quality": "completed",
			"publication_status": "eligible",
			"catalog_version": "2026.12.19",
			"catalog_hash": "cat123",
			"portfolio_totals": {
				"total_due": 61,
				"passed_count": 61,
				"failed_count": 0,
				"warning_count": 0,
				"not_applicable_count": 0,
				"not_evaluated_count": 0,
				"failed_required_count": 0,
				"not_evaluated_required_count": 0,
				"applicable_count": 61,
				"executed_applicable_count": 61,
				"passed_of_total_ratio": 1.0,
				"executed_of_applicable_ratio": 1.0
			},
			"checks_count": 61,
			"observations_count": 61,
			"affected_policy_count": 0,
			"total_exception_count": 0,
			"truncated_exception_count": 0,
			"has_unavailable_required_store": false,
			"summary_digest": "sumhash123",
			"aud01_passed": true,
			"aud02_passed": true,
			"aud03_passed": true,
			"detail": "assurance summary verified"
		},
		"decrement_mode": {
			"mode": "discrete_stochastic",
			"seed": 451
		},
		"operations_governance": {
			"format_version": "v1",
			"ops_id": "inspect-contract-run-1",
			"require_release_review": true,
			"tier_schedule": [
				{
					"tier": "preflight",
					"cadence": "every_applicable_run",
					"accountable_role": "platform_ops",
					"control_families": ["NUM", "ASM"],
					"required_evidence": ["numerical_policy_frozen"],
					"mandatory_full_population": true
				}
			],
			"tiers_executed": [
				"preflight",
				"inline_invariants",
				"post_run_reconciliation",
				"risk_based_sample",
				"regression_suite",
				"model_release_review"
			],
			"sample_plan": {
				"population_id": "pop-1",
				"population_size": 30,
				"seed": 20261219,
				"target_sample_size": 4,
				"inclusion_rules": ["stratified_sha256"],
				"selected_ids": ["POL-1", "POL-2"]
			},
			"worker_counts_verified": [1, 4],
			"worker_selection_invariant": true,
			"retention": {
				"total_success_count": 29,
				"max_abs_residual": 0.0,
				"total_exception_count": 1,
				"preserved_exception_ids": ["POL-99"],
				"out_of_sample_exceptions_caught": 1
			},
			"ops01_passed": true,
			"ops02_passed": true,
			"ops03_passed": true,
			"report_digest": "opsdig123",
			"detail": "operations governance verified"
		}
	}`
	if err := os.WriteFile(filepath.Join(runsDir, "inspect-contract-run-1.json"), []byte(manifestJSON), 0o600); err != nil {
		t.Fatalf("write manifest: %v", err)
	}

	cmd := exec.Command(bin, "inspect", "--data-dir", dataDir, "--output-dir", outDir)
	raw, err := cmd.Output()
	if err != nil {
		t.Fatalf("rips-engine inspect failed: %v", err)
	}

	var cat InspectCatalog
	if err := json.Unmarshal(raw, &cat); err != nil {
		t.Fatalf("unmarshal inspect JSON into InspectCatalog: %v", err)
	}

	if len(cat.Runs) != 1 {
		t.Fatalf("got %d runs, want 1", len(cat.Runs))
	}
	run := cat.Runs[0]
	if got := run.ReinvestmentModes["UL_STD"]; got != "duration_target(7.0y)" {
		t.Errorf("ReinvestmentModes[UL_STD] = %q, want duration_target(7.0y)", got)
	}
	if got := run.PhnyFlags["UL_STD/HighYield@120mo"]; got != "net_spread 3.4% > 3.0%" {
		t.Errorf("PhnyFlags[UL_STD/HighYield@120mo] = %q, want net_spread 3.4%% > 3.0%%", got)
	}
	if got := run.ScenarioBasedReserves["UL_STD/calm"]; got != "report_only · 16 scenarios" {
		t.Errorf("ScenarioBasedReserves[UL_STD/calm] = %q, want report_only · 16 scenarios", got)
	}
	if r, ok := run.ResolvedValuationRules["UL_STD@c1_stat_2027"]["statutory"]; !ok || r.Edition != "2027" || r.PolicyCount != 4 {
		t.Errorf("ResolvedValuationRules[UL_STD@c1_stat_2027][statutory] = %+v, want edition=2027 policy_count=4", r)
	}
	if run.NumericalPolicy == nil || run.NumericalPolicy.PolicyVersion != "2026.12.1" || run.NumericalPolicy.PolicyHash != "abc123" {
		t.Errorf("NumericalPolicy = %+v, want version=2026.12.1 hash=abc123", run.NumericalPolicy)
	}
	if run.PopulationVerification == nil || !run.PopulationVerification.Pop01Passed || !run.PopulationVerification.Pop02Passed || !run.PopulationVerification.Pop03Passed || run.PopulationVerification.ContractualSettlementCount != 2 {
		t.Errorf("PopulationVerification = %+v, want all passed with contractual_settlement_count=2", run.PopulationVerification)
	}
	if run.ContractValueVerification == nil || run.ContractValueVerification.ApplicablePoliciesChecked != 10 || run.ContractValueVerification.PolicyMonthCount != 10 || run.ContractValueVerification.HasFirstDifferingEvent() || !run.ContractValueVerification.Av01Passed || !run.ContractValueVerification.Av02Passed || !run.ContractValueVerification.Av03Passed {
		t.Errorf("ContractValueVerification = %+v, want 10/10 all passed without differing event", run.ContractValueVerification)
	}
	if run.ReinsuranceVerification == nil || run.ReinsuranceVerification.ObservationsChecked != 10 || run.ReinsuranceVerification.BlockMonthsChecked != 12 || run.ReinsuranceVerification.MultiScenarioBlocksChecked != 1 || run.ReinsuranceVerification.HasFirstDifferingEvent() || !run.ReinsuranceVerification.Rei01Passed || !run.ReinsuranceVerification.Rei02Passed || !run.ReinsuranceVerification.Rei03Passed {
		t.Errorf("ReinsuranceVerification = %+v, want 10 obs / 12 block-months / 1 ms block all passed without differing event", run.ReinsuranceVerification)
	}
	if run.ReserveCoverageVerification == nil || run.ReserveCoverageVerification.ExpectedUnitsChecked != 20 || run.ReserveCoverageVerification.ProducedObservationsChecked != 20 || run.ReserveCoverageVerification.BlockBridgesChecked != 2 || run.ReserveCoverageVerification.HasFirstDifferingEvent() || !run.ReserveCoverageVerification.Rsv01Passed || !run.ReserveCoverageVerification.Rsv02Passed || !run.ReserveCoverageVerification.Rsv03Passed {
		t.Errorf("ReserveCoverageVerification = %+v, want 20/20/2 all passed without differing event", run.ReserveCoverageVerification)
	}
	if run.AssetVerification == nil || run.AssetVerification.HoldingsChecked != 6 || run.AssetVerification.BlockMonthsChecked != 3 || run.AssetVerification.PortfolioMonthsChecked != 3 || run.AssetVerification.HasFirstDifferingEvent() || !run.AssetVerification.Ast01Passed || !run.AssetVerification.Ast02Passed || !run.AssetVerification.Ast03Passed {
		t.Errorf("AssetVerification = %+v, want 6/3/3 all passed without differing event", run.AssetVerification)
	}
	if run.AccountingVerification == nil || run.AccountingVerification.ExpectedPostableEvents != 12 || run.AccountingVerification.MatchedJournalGroups != 12 || run.AccountingVerification.UnbalancedJournals != 0 || run.AccountingVerification.WorkingStoreState != "unavailable" || run.AccountingVerification.PermanentRollupState != "unavailable" || run.AccountingVerification.HasFirstDifferingEvent() || !run.AccountingVerification.Acc01Passed || !run.AccountingVerification.Acc02Passed || !run.AccountingVerification.Acc03Passed {
		t.Errorf("AccountingVerification = %+v, want 12/12 balanced unavailable stores all passed without differing event", run.AccountingVerification)
	}
	if run.ReferenceVerification == nil || run.ReferenceVerification.PortfolioVersion != "v1" || run.ReferenceVerification.CasesTotal != 12 || run.ReferenceVerification.CasesPassed != 12 || !run.ReferenceVerification.Ref01Passed || !run.ReferenceVerification.Ref02Passed || !run.ReferenceVerification.Ref03Passed {
		t.Errorf("ReferenceVerification = %+v, want v1 12/12 passed", run.ReferenceVerification)
	}
	if run.ExecutionEquivalence == nil || run.ExecutionEquivalence.RoutesCount() != 2 || run.ExecutionEquivalence.ComparisonsCount() != 1 || run.ExecutionEquivalence.CoverageGapsCount() != 2 || run.ExecutionEquivalence.HasFirstDivergence() || !run.ExecutionEquivalence.Eqv01Passed || !run.ExecutionEquivalence.Eqv02Passed || !run.ExecutionEquivalence.Eqv03Passed {
		t.Errorf("ExecutionEquivalence = %+v, want 2 routes / 1 comparison / 2 gaps / all passed", run.ExecutionEquivalence)
	}
	if run.PropertyVerification == nil || run.PropertyVerification.Seed != 20261215 || run.PropertyVerification.TotalCasesExecuted != 30 || run.PropertyVerification.TotalRegressionsExecuted != 4 || run.PropertyVerification.AnyVacuous || !run.PropertyVerification.Prop01Passed || !run.PropertyVerification.Prop02Passed || !run.PropertyVerification.Prop03Passed {
		t.Errorf("PropertyVerification = %+v, want seed=20261215 30 cases / 4 regressions / all passed", run.PropertyVerification)
	}
	if run.MetamorphicVerification == nil || run.MetamorphicVerification.Seed != 20261215 || run.MetamorphicVerification.ApplicableCount != 10 || run.MetamorphicVerification.ExcludedCount != 2 || run.MetamorphicVerification.Vacuous || !run.MetamorphicVerification.Meta01Passed || !run.MetamorphicVerification.Meta02Passed || !run.MetamorphicVerification.Meta03Passed {
		t.Errorf("MetamorphicVerification = %+v, want seed=20261215 10 applicable / 2 excluded / all passed", run.MetamorphicVerification)
	}
	if run.ReplayProvenance == nil || run.ReplayProvenance.FormatVersion != "v1" || run.ReplayProvenance.ArtifactCount != 3 || run.ReplayProvenance.MarketInputCount != 2 || run.ReplayProvenance.ComputationalArtifactCount != 1 {
		t.Errorf("ReplayProvenance = %+v, want v1 3 artifacts (2 market / 1 computational)", run.ReplayProvenance)
	}
	if run.ReplayVerification == nil || run.ReplayVerification.Outcome != "exact_reproduction" || run.ReplayVerification.VerifiedArtifacts != 3 || !run.ReplayVerification.Rep01Passed || !run.ReplayVerification.Rep02Passed || !run.ReplayVerification.Rep03Passed {
		t.Errorf("ReplayVerification = %+v, want exact_reproduction 3/3 all passed", run.ReplayVerification)
	}
	if run.RunComparison == nil || run.RunComparison.CompareID != "inspect-contract-run-1" || run.RunComparison.Classification != "single_factor_isolated" || !run.RunComparison.Cmp01Passed || !run.RunComparison.Cmp02Passed || !run.RunComparison.Cmp03Passed || len(run.RunComparison.ManifestDiff.ChangedCategories) != 1 || run.RunComparison.ManifestDiff.ChangedCategories[0] != "valuation_rule_edition" {
		t.Errorf("RunComparison = %+v, want single_factor_isolated with valuation_rule_edition all passed", run.RunComparison)
	}
	if run.ReserveMovementBridge == nil || run.ReserveMovementBridge.BridgeID != "inspect-contract-run-1" || run.ReserveMovementBridge.NetUnexplainedResidual != 0.0 || run.ReserveMovementBridge.GrossAbsUnexplainedResidual != 0.0 || run.ReserveMovementBridge.BreachingScopeCount != 0 || !run.ReserveMovementBridge.Mov01Passed || !run.ReserveMovementBridge.Mov02Passed || !run.ReserveMovementBridge.Mov03Passed {
		t.Errorf("ReserveMovementBridge = %+v, want zero residual all passed", run.ReserveMovementBridge)
	}
	if run.AssuranceSummary == nil || run.AssuranceSummary.AssuranceID != "inspect-contract-run-1" || run.AssuranceSummary.SummaryDigest != "sumhash123" || run.AssuranceSummary.ChecksCount != 61 || !run.AssuranceSummary.Aud01Passed || !run.AssuranceSummary.Aud02Passed || !run.AssuranceSummary.Aud03Passed {
		t.Errorf("AssuranceSummary = %+v, want 61 checks all passed", run.AssuranceSummary)
	}
	if run.OperationsGovernance == nil || run.OperationsGovernance.OpsID != "inspect-contract-run-1" || run.OperationsGovernance.ReportDigest != "opsdig123" || !run.OperationsGovernance.WorkerSelectionInvariant || !run.OperationsGovernance.Ops01Passed || !run.OperationsGovernance.Ops02Passed || !run.OperationsGovernance.Ops03Passed {
		t.Errorf("OperationsGovernance = %+v, want invariant operations governance all passed", run.OperationsGovernance)
	}
	if run.DecrementMode == nil || run.DecrementMode.Mode != "discrete_stochastic" || run.DecrementMode.Seed == nil || *run.DecrementMode.Seed != 451 {
		t.Errorf("DecrementMode = %+v, want discrete_stochastic seed 451", run.DecrementMode)
	}

	// Verify bundles that declare expense / commission sections actually populate items.
	foundExpenses := false
	foundCommissions := false
	for _, b := range cat.Bundles {
		if b.SectionsPresent.ExpensesItems {
			if len(b.Sections.ExpenseItems) == 0 {
				t.Errorf("bundle %q has sections_present.expenses_items=true but empty expense_items", b.BundleID)
			} else {
				foundExpenses = true
			}
		}
		if b.SectionsPresent.Commissions {
			if len(b.Sections.CommissionItems) == 0 {
				t.Errorf("bundle %q has sections_present.commissions=true but empty commission_items", b.BundleID)
			} else {
				foundCommissions = true
			}
		}
	}
	if !foundExpenses {
		t.Errorf("expected at least one shipped bundle with populated expense_items")
	}
	if !foundCommissions {
		t.Errorf("expected at least one shipped bundle with populated commission_items")
	}
}

func TestLoadMonthlyResults_PreservesAllCashFlowFieldsAndRealizedGains(t *testing.T) {
	outDir := t.TempDir()
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}
	payload := `{
		"BLK_UL": [{
			"month": 12,
			"credited_rate": 0.04,
			"earned_rate": 0.05,
			"cash_flows": {
				"premiums_received": 1000.0,
				"death_claims_paid": 120.0,
				"surrender_benefits_paid": 80.0,
				"maturity_benefits_paid": 50.0,
				"expenses_paid": 25.0,
				"policy_charges_deducted": 45.0,
				"acquisition_expense": 15.0,
				"maintenance_expense": 10.0,
				"net_cash_flow": 680.0
			},
			"total_account_value": 50000.0,
			"total_policy_loans": 1200.0,
			"policy_count": 10,
			"realized_gains": -37.5
		}]
	}`
	if err := os.WriteFile(filepath.Join(runsDir, "run-monthly-fields_monthly.json"), []byte(payload), 0o600); err != nil {
		t.Fatalf("write monthly json: %v", err)
	}

	got, err := LoadMonthlyResults(outDir, "run-monthly-fields")
	if err != nil {
		t.Fatalf("LoadMonthlyResults: %v", err)
	}
	row := got["BLK_UL"][0]
	if row.CashFlows.MaturityBenefitsPaid != 50.0 {
		t.Errorf("MaturityBenefitsPaid = %v, want 50.0", row.CashFlows.MaturityBenefitsPaid)
	}
	if row.CashFlows.PolicyChargesDeducted != 45.0 {
		t.Errorf("PolicyChargesDeducted = %v, want 45.0", row.CashFlows.PolicyChargesDeducted)
	}
	if row.CashFlows.AcquisitionExpense != 15.0 {
		t.Errorf("AcquisitionExpense = %v, want 15.0", row.CashFlows.AcquisitionExpense)
	}
	if row.CashFlows.MaintenanceExpense != 10.0 {
		t.Errorf("MaintenanceExpense = %v, want 10.0", row.CashFlows.MaintenanceExpense)
	}
	if row.RealizedGains != -37.5 {
		t.Errorf("RealizedGains = %v, want -37.5", row.RealizedGains)
	}
}

func TestInspectContract_ExposesAuthoritativeControlCatalog(t *testing.T) {
	bin := findRipsEngineBinary(t)
	root := repoRootForCatalogTests()
	dataDir := filepath.Join(root, "starter", "data")
	outDir := t.TempDir()

	cmd := exec.Command(bin, "inspect", "--data-dir", dataDir, "--output-dir", outDir)
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("rips-engine inspect failed: %v", err)
	}
	var cat InspectCatalog
	if err := json.Unmarshal(out, &cat); err != nil {
		t.Fatalf("unmarshal InspectCatalog: %v", err)
	}
	if cat.ControlCatalog == nil {
		t.Fatal("expected non-nil control_catalog in inspect output")
	}
	if err := cat.ControlCatalog.Validate(); err != nil {
		t.Fatalf("invalid control_catalog from inspect: %v", err)
	}
	if cat.ControlCatalog.CatalogVersion != engine.CurrentControlCatalogVersion {
		t.Fatalf("control_catalog version = %q, want %q", cat.ControlCatalog.CatalogVersion, engine.CurrentControlCatalogVersion)
	}
}
