package jobs

import (
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

func repoRootForJobsTests() string {
	_, thisFile, _, _ := runtime.Caller(0)
	return filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
}

// runRealEngineAndReadManifest invokes `rips-engine run --dry-run --write-monthly-json`
// so the engine skips ClickHouse network I/O while resolving `RunConfig` for real
// and writing the local `RunManifest` (including effective `captured_tables`).
func runRealEngineAndReadManifest(t *testing.T, bin string, cfgJSON []byte, jobID string) map[string]any {
	t.Helper()
	root := repoRootForJobsTests()
	dataDir := filepath.Join(root, "starter", "data")
	outDir := t.TempDir()
	cfgPath := filepath.Join(outDir, "cfg.json")
	if err := os.WriteFile(cfgPath, cfgJSON, 0o600); err != nil {
		t.Fatalf("write config: %v", err)
	}

	cmd := exec.Command(bin, "run",
		"--dry-run",
		"--write-monthly-json",
		"--config", cfgPath,
		"--data-dir", dataDir,
		"--output-dir", outDir,
		"--job-id", jobID,
	)
	stdout, err := cmd.Output()
	if err != nil {
		engineRunFailure(t, bin, err, stdout)
	}

	var manifestPath string
	for _, line := range strings.Split(strings.TrimSpace(string(stdout)), "\n") {
		var ev struct {
			Type         string `json:"type"`
			ManifestPath string `json:"manifest_path"`
		}
		if json.Unmarshal([]byte(line), &ev) == nil && ev.Type == "run_completed" {
			manifestPath = ev.ManifestPath
		}
	}
	if manifestPath == "" {
		t.Fatalf("no run_completed manifest_path in stdout (%s):\n%s", jobID, string(stdout))
	}

	manifestBytes, err := os.ReadFile(manifestPath)
	if err != nil {
		t.Fatalf("read manifest (%s at %s): %v", jobID, manifestPath, err)
	}
	var manifest map[string]any
	if err := json.Unmarshal(manifestBytes, &manifest); err != nil {
		t.Fatalf("parse manifest (%s): %v", jobID, err)
	}
	return manifest
}

func capturedTablesFromManifest(t *testing.T, manifest map[string]any) []string {
	t.Helper()
	raw, ok := manifest["captured_tables"]
	if !ok || raw == nil {
		return nil
	}
	items, ok := raw.([]any)
	if !ok {
		t.Fatalf("captured_tables unexpected type %T: %v", raw, raw)
	}
	out := make([]string, len(items))
	for i, item := range items {
		out[i], _ = item.(string)
	}
	return out
}

// prepareViaServerPipeline simulates POST /api/jobs strict decode ->
// Manager.Enqueue (NormalizeTracestore + DB JSON marshal) -> worker
// engine.PrepareRunConfig.
func prepareViaServerPipeline(t *testing.T, rawJSON []byte) []byte {
	t.Helper()
	var req CreateJobRequest
	dec := json.NewDecoder(bytes.NewReader(rawJSON))
	dec.DisallowUnknownFields()
	dec.UseNumber()
	if err := dec.Decode(&req); err != nil {
		t.Fatalf("strict API decode: %v", err)
	}
	req.NormalizeTracestore()
	stored, err := json.Marshal(&req)
	if err != nil {
		t.Fatalf("storage marshal: %v", err)
	}
	prep, err := engine.PrepareRunConfig(stored)
	if err != nil {
		t.Fatalf("PrepareRunConfig: %v", err)
	}
	return prep.EngineJSON
}

// TestPartialTracestoreParity_RealEngineAcrossAllSubmissionPaths verifies #628
// PR 1A and #630 (CFG-01, CFG-03): partial `tracestore` configurations yield
// identical effective `captured_tables` in the real Rust engine across direct
// CLI JSON, un-normalized Go WriteTempFile, server API + worker PrepareRunConfig,
// run-set RFC 7396 merge-patch overrides (including null reset), and TOML upload.
func TestPartialTracestoreParity_RealEngineAcrossAllSubmissionPaths(t *testing.T) {
	bin := findEngineBinary(t)

	t.Run("enabling_only_calculation_trace_keeps_five_default_on_writes", func(t *testing.T) {
		directJSON := []byte(`{
			"owner": "parity-test",
			"projection_date": "2026-01-01",
			"products": ["ul_starter"],
			"contract_file": "inforce/starter_policies.csv",
			"projection_months": 1,
			"parallel": false,
			"tracestore": {
				"write_calculation_trace": true
			}
		}`)

		wantTables := []string{
			"policy_monthly_period",
			"policy_reserve_breakdown",
			"block_asset_monthly",
			"block_liability_monthly",
			"block_scenario_reserve",
			"policy_calculation_trace",
		}

		// 1. Direct CLI JSON -> rips-engine.
		directGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, directJSON, "cfg01-direct-trace"))
		if !reflect.DeepEqual(directGot, wantTables) {
			t.Fatalf("direct Rust captured_tables = %v, want %v", directGot, wantTables)
		}

		// 2. Un-normalized Go RunConfig -> WriteTempFile -> rips-engine.
		var rawReq CreateJobRequest
		if err := json.Unmarshal(directJSON, &rawReq); err != nil {
			t.Fatalf("unmarshal: %v", err)
		}
		tmpPath, err := toEngineConfig(&rawReq).WriteTempFile("cfg01-unnorm")
		if err != nil {
			t.Fatalf("WriteTempFile: %v", err)
		}
		defer func() { _ = os.Remove(tmpPath) }()
		unnormBytes, err := os.ReadFile(tmpPath)
		if err != nil {
			t.Fatalf("read temp: %v", err)
		}
		unnormGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, unnormBytes, "cfg01-unnorm-trace"))
		if !reflect.DeepEqual(unnormGot, wantTables) {
			t.Fatalf("un-normalized Go captured_tables = %v, want %v\nJSON:\n%s", unnormGot, wantTables, string(unnormBytes))
		}

		// 3. API intake -> NormalizeTracestore -> storage -> worker PrepareRunConfig -> rips-engine.
		serverBytes := prepareViaServerPipeline(t, directJSON)
		serverGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, serverBytes, "cfg01-server-trace"))
		if !reflect.DeepEqual(serverGot, wantTables) {
			t.Fatalf("server+worker captured_tables = %v, want %v\nJSON:\n%s", serverGot, wantTables, string(serverBytes))
		}

		// 4. Run-set MergeOverrides -> NormalizeTracestore -> PrepareRunConfig -> rips-engine.
		base := CreateJobRequest{
			Owner:            "parity-test",
			ProjectionDate:   "2026-01-01",
			Products:         []string{"ul_starter"},
			ContractFile:     "inforce/starter_policies.csv",
			ProjectionMonths: engine.IntPtr(1),
		}
		merged, err := MergeOverrides(base, map[string]any{
			"tracestore": map[string]any{
				"write_calculation_trace": true,
			},
		})
		if err != nil {
			t.Fatalf("MergeOverrides: %v", err)
		}
		merged.NormalizeTracestore()
		mergedRaw, _ := json.Marshal(&merged)
		mergedPrep, err := engine.PrepareRunConfig(mergedRaw)
		if err != nil {
			t.Fatalf("PrepareRunConfig(merged): %v", err)
		}
		mergedGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, mergedPrep.EngineJSON, "cfg01-runset-trace"))
		if !reflect.DeepEqual(mergedGot, wantTables) {
			t.Fatalf("run-set merged captured_tables = %v, want %v", mergedGot, wantTables)
		}

		// 5. TOML run-set upload -> ParseRunSetTOML -> MergeOverrides -> NormalizeTracestore -> rips-engine.
		tomlSrc := `
name = "tracestore-partial-upload"

[base]
owner = "parity-test"
projection_date = "2026-01-01"
products = ["ul_starter"]
contract_file = "inforce/starter_policies.csv"
projection_months = 1

[[variant]]
name = "calc-trace-on"
[variant.tracestore]
write_calculation_trace = true
`
		rsReq, err := ParseRunSetTOML([]byte(tomlSrc))
		if err != nil {
			t.Fatalf("ParseRunSetTOML: %v", err)
		}
		tomlMerged, err := MergeOverrides(rsReq.Base, rsReq.Variants[0].Overrides)
		if err != nil {
			t.Fatalf("MergeOverrides(TOML): %v", err)
		}
		tomlMerged.NormalizeTracestore()
		tomlRaw, _ := json.Marshal(&tomlMerged)
		tomlPrep, err := engine.PrepareRunConfig(tomlRaw)
		if err != nil {
			t.Fatalf("PrepareRunConfig(TOML): %v", err)
		}
		tomlGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, tomlPrep.EngineJSON, "cfg01-toml-trace"))
		if !reflect.DeepEqual(tomlGot, wantTables) {
			t.Fatalf("TOML upload captured_tables = %v, want %v", tomlGot, wantTables)
		}
	})

	t.Run("disabling_only_monthly_periods_changes_only_that_switch_and_null_resets", func(t *testing.T) {
		disableMonthlyJSON := []byte(`{
			"owner": "parity-test",
			"projection_date": "2026-01-01",
			"products": ["ul_starter"],
			"contract_file": "inforce/starter_policies.csv",
			"projection_months": 1,
			"parallel": false,
			"tracestore": {
				"write_monthly_periods": false
			}
		}`)

		wantFourTables := []string{
			"policy_reserve_breakdown",
			"block_asset_monthly",
			"block_liability_monthly",
			"block_scenario_reserve",
		}

		directGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, disableMonthlyJSON, "cfg01-direct-nomonthly"))
		serverGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, prepareViaServerPipeline(t, disableMonthlyJSON), "cfg01-server-nomonthly"))
		if !reflect.DeepEqual(directGot, wantFourTables) || !reflect.DeepEqual(serverGot, wantFourTables) {
			t.Fatalf("disable monthly mismatch: direct=%v server=%v want=%v", directGot, serverGot, wantFourTables)
		}

		// RFC 7396 `null` on `write_monthly_periods` removes the explicit `false`
		// override so it resolves back to default `true`.
		var baseWithOptOut CreateJobRequest
		if err := json.Unmarshal(disableMonthlyJSON, &baseWithOptOut); err != nil {
			t.Fatalf("unmarshal baseWithOptOut: %v", err)
		}
		resetReq, err := MergeOverrides(baseWithOptOut, map[string]any{
			"tracestore": map[string]any{
				"write_monthly_periods": nil,
			},
		})
		if err != nil {
			t.Fatalf("MergeOverrides(null reset): %v", err)
		}
		resetReq.NormalizeTracestore()
		resetRaw, _ := json.Marshal(&resetReq)
		resetPrep, err := engine.PrepareRunConfig(resetRaw)
		if err != nil {
			t.Fatalf("PrepareRunConfig(reset): %v", err)
		}
		wantFiveDefaultTables := []string{
			"policy_monthly_period",
			"policy_reserve_breakdown",
			"block_asset_monthly",
			"block_liability_monthly",
			"block_scenario_reserve",
		}
		resetGot := capturedTablesFromManifest(t, runRealEngineAndReadManifest(t, bin, resetPrep.EngineJSON, "cfg01-null-reset"))
		if !reflect.DeepEqual(resetGot, wantFiveDefaultTables) {
			t.Fatalf("RFC 7396 null reset captured_tables = %v, want %v", resetGot, wantFiveDefaultTables)
		}
	})
}

// TestExplicitZeroHorizonReachesEngineValidation_RealEngine verifies #630
// Acceptance Criterion #2: an explicit `"projection_months": 0` submitted via
// API, run-set override, or TOML upload survives Go serialization (`*int`) and
// fails visibly in `rips-engine` validation rather than silently becoming 120.
func TestExplicitZeroHorizonReachesEngineValidation_RealEngine(t *testing.T) {
	bin := findEngineBinary(t)
	root := repoRootForJobsTests()
	dataDir := filepath.Join(root, "starter", "data")

	assertEngineRejectsZeroHorizon := func(t *testing.T, label string, engineJSON []byte) {
		t.Helper()
		if !strings.Contains(string(engineJSON), `"projection_months": 0`) &&
			!strings.Contains(string(engineJSON), `"projection_months":0`) {
			t.Fatalf("%s dropped explicit projection_months=0 from JSON:\n%s", label, string(engineJSON))
		}
		outDir := t.TempDir()
		cfgPath := filepath.Join(outDir, "zero.json")
		if err := os.WriteFile(cfgPath, engineJSON, 0o600); err != nil {
			t.Fatalf("write config: %v", err)
		}
		cmd := exec.Command(bin, "run", "--dry-run", "--config", cfgPath, "--data-dir", dataDir, "--output-dir", outDir)
		out, err := cmd.CombinedOutput()
		if err == nil {
			t.Fatalf("%s: expected rips-engine to reject projection_months=0, but it succeeded!\nstdout:\n%s", label, string(out))
		}
		if !strings.Contains(string(out), `"type":"validation_error"`) || !strings.Contains(string(out), "projection_months") {
			t.Fatalf("%s: expected validation_error mentioning projection_months, got:\n%s", label, string(out))
		}
	}

	// 1. Direct API JSON -> PrepareRunConfig.
	apiZero := prepareViaServerPipeline(t, []byte(`{
		"owner": "zero-test",
		"projection_date": "2026-01-01",
		"products": ["ul_starter"],
		"contract_file": "inforce/starter_policies.csv",
		"projection_months": 0
	}`))
	assertEngineRejectsZeroHorizon(t, "api_zero_horizon", apiZero)

	// 2. Run-set MergeOverrides overriding base 120 -> 0.
	base120 := CreateJobRequest{
		Owner:            "zero-test",
		ProjectionDate:   "2026-01-01",
		Products:         []string{"ul_starter"},
		ContractFile:     "inforce/starter_policies.csv",
		ProjectionMonths: engine.IntPtr(120),
	}
	mergedZero, err := MergeOverrides(base120, map[string]any{"projection_months": 0})
	if err != nil {
		t.Fatalf("MergeOverrides(0): %v", err)
	}
	mergedZero.NormalizeTracestore()
	mergedRaw, _ := json.Marshal(&mergedZero)
	mergedPrep, err := engine.PrepareRunConfig(mergedRaw)
	if err != nil {
		t.Fatalf("PrepareRunConfig(mergedZero): %v", err)
	}
	assertEngineRejectsZeroHorizon(t, "runset_override_zero_horizon", mergedPrep.EngineJSON)

	// 3. TOML upload setting projection_months = 0 in variant.
	tomlZero, err := ParseRunSetTOML([]byte(`
name = "zero-horizon-upload"

[base]
owner = "zero-test"
projection_date = "2026-01-01"
products = ["ul_starter"]
contract_file = "inforce/starter_policies.csv"
projection_months = 120

[[variant]]
name = "bad-zero"
projection_months = 0
`))
	if err != nil {
		t.Fatalf("ParseRunSetTOML: %v", err)
	}
	tomlMerged, err := MergeOverrides(tomlZero.Base, tomlZero.Variants[0].Overrides)
	if err != nil {
		t.Fatalf("MergeOverrides(tomlZero): %v", err)
	}
	tomlRaw, _ := json.Marshal(&tomlMerged)
	tomlPrep, err := engine.PrepareRunConfig(tomlRaw)
	if err != nil {
		t.Fatalf("PrepareRunConfig(tomlZero): %v", err)
	}
	assertEngineRejectsZeroHorizon(t, "toml_upload_zero_horizon", tomlPrep.EngineJSON)
}

// TestMergeOverrides_PreservesUint64SeedsAbove2Pow53 ensures 64-bit RNG seeds
// > 2^53 survive run-set base/variant round-trips without float64 rounding.
func TestMergeOverrides_PreservesUint64SeedsAbove2Pow53(t *testing.T) {
	base := CreateJobRequest{
		Owner:          "seed-test",
		ProjectionDate: "2025-01-01",
		ContractFile:   "contracts/golden_audit_nb.csv",
		Audit: &engine.AuditConfig{
			SampleRate: 0.1,
			SampleSeed: 9007199254740993, // 2^53 + 1
		},
		InnerLoop: &engine.InnerLoopConfig{
			Frequency:  "annual",
			Stochastic: json.RawMessage(`{"num_scenarios":10,"cte_level":0.7,"seed":18446744073709551615,"scenario_template_file":"scenarios/goes.toml"}`),
		},
	}

	// Simulate UseNumber()-decoded JSON overrides (as in handlers_runset.go).
	var overrides map[string]any
	dec := json.NewDecoder(strings.NewReader(`{"mortality_multiplier":1.05}`))
	dec.UseNumber()
	if err := dec.Decode(&overrides); err != nil {
		t.Fatalf("decode overrides: %v", err)
	}

	merged, err := MergeOverrides(base, overrides)
	if err != nil {
		t.Fatalf("MergeOverrides: %v", err)
	}
	if merged.Audit == nil || merged.Audit.SampleSeed != 9007199254740993 {
		t.Fatalf("base audit.sample_seed corrupted: got %+v, want 9007199254740993", merged.Audit)
	}
	raw, _ := json.Marshal(&merged)
	prep, err := engine.PrepareRunConfig(raw)
	if err != nil {
		t.Fatalf("PrepareRunConfig: %v", err)
	}
	emitted := string(prep.EngineJSON)
	if !strings.Contains(emitted, "9007199254740993") || !strings.Contains(emitted, "18446744073709551615") {
		t.Fatalf("64-bit seeds lost precision after MergeOverrides + PrepareRunConfig:\n%s", emitted)
	}

	// Also verify overriding audit.sample_seed directly with another >2^53 seed.
	var seedOverride map[string]any
	dec2 := json.NewDecoder(strings.NewReader(`{"audit":{"sample_seed":9007199254740995}}`))
	dec2.UseNumber()
	if err := dec2.Decode(&seedOverride); err != nil {
		t.Fatalf("decode seedOverride: %v", err)
	}
	merged2, err := MergeOverrides(base, seedOverride)
	if err != nil {
		t.Fatalf("MergeOverrides(seedOverride): %v", err)
	}
	if merged2.Audit == nil || merged2.Audit.SampleSeed != 9007199254740995 {
		t.Fatalf("override audit.sample_seed corrupted: got %+v, want 9007199254740995", merged2.Audit)
	}
}

// TestStrictNestedAndTaggedConfigAndAttributionRefusal_RealEngine verifies #628
// PR 1B and #630 (CFG-02, CFG-03):
//   - a valid amortizing reinvestment structure passes preflight,
//   - a misspelled amortization field (`ramp_month`), an unwired `attribution: true`
//     request, and an invalid unit (`audit.sample_rate: 5.0`) each fail visibly
//     before calculation naming the offending field and corrective guidance,
//   - historical stored job blobs carrying retired keys or `attribution: true`
//     remain readable while InspectStoredRunConfig flags every irreproducible setting.
func TestStrictNestedAndTaggedConfigAndAttributionRefusal_RealEngine(t *testing.T) {
	bin := findEngineBinary(t)
	root := repoRootForJobsTests()
	dataDir := filepath.Join(root, "starter", "data")

	runDryRun := func(t *testing.T, cfgJSON []byte) (error, string) {
		t.Helper()
		outDir := t.TempDir()
		cfgPath := filepath.Join(outDir, "cfg.json")
		if err := os.WriteFile(cfgPath, cfgJSON, 0o600); err != nil {
			t.Fatalf("write config: %v", err)
		}
		cmd := exec.Command(bin, "run", "--dry-run", "--config", cfgPath, "--data-dir", dataDir, "--output-dir", outDir)
		out, err := cmd.CombinedOutput()
		return err, string(out)
	}

	// 1. Passing reproducible example: valid amortizing reinvestment structure + bond_portfolio.
	passingJSON := prepareViaServerPipeline(t, []byte(`{
		"owner": "cfg02-pass",
		"projection_date": "2026-01-01",
		"products": ["ul_starter"],
		"contract_file": "inforce/starter_policies.csv",
		"projection_months": 1,
		"asset_model": "bond_portfolio",
		"audit": { "sample_rate": 0.05 },
		"reinvestment": {
			"asset_classes": {
				"private_credit": {
					"rating": "2",
					"entry_spreads": [{"tenor_months": 60, "spread": 0.025}],
					"p_default": 0.005,
					"recovery": 0.60,
					"investment_expense": 0.0015,
					"liquidity_tier": "restricted",
					"structure": {
						"kind": "amortizing",
						"ramp_months": 24,
						"max_cdr": 0.35
					}
				}
			}
		}
	}`))
	if err, out := runDryRun(t, passingJSON); err != nil {
		t.Fatalf("expected valid amortizing config to pass, failed: %v\noutput:\n%s", err, out)
	}

	// 2. Deliberately failing example A: misspelled amortization field (`ramp_month`).
	badAmortJSON := prepareViaServerPipeline(t, []byte(`{
		"owner": "cfg02-bad-amort",
		"projection_date": "2026-01-01",
		"products": ["ul_starter"],
		"contract_file": "inforce/starter_policies.csv",
		"projection_months": 1,
		"asset_model": "bond_portfolio",
		"reinvestment": {
			"asset_classes": {
				"private_credit": {
					"rating": "2",
					"entry_spreads": [{"tenor_months": 60, "spread": 0.025}],
					"p_default": 0.005,
					"recovery": 0.60,
					"investment_expense": 0.0015,
					"liquidity_tier": "restricted",
					"structure": {
						"kind": "amortizing",
						"ramp_month": 24
					}
				}
			}
		}
	}`))
	if err, out := runDryRun(t, badAmortJSON); err == nil {
		t.Fatalf("expected misspelled amortization field ramp_month to fail, but succeeded:\n%s", out)
	} else if !strings.Contains(out, `"type":"validation_error"`) ||
		!strings.Contains(out, "ramp_month") ||
		!strings.Contains(out, "ramp_months") {
		t.Fatalf("expected validation_error naming ramp_month and expected ramp_months, got:\n%s", out)
	}

	// 3. Deliberately failing example B: unwired `attribution: true` rejected by both Go ValidateSettings and real rips-engine.
	var attrReq CreateJobRequest
	if err := json.Unmarshal([]byte(`{
		"owner": "cfg02-attr",
		"projection_date": "2026-01-01",
		"products": ["ul_starter"],
		"contract_file": "inforce/starter_policies.csv",
		"projection_months": 1,
		"attribution": true
	}`), &attrReq); err != nil {
		t.Fatalf("unmarshal attrReq: %v", err)
	}
	if issues := attrReq.ValidateSettings(); len(issues) == 0 || !strings.Contains(issues[0], "attribution: true") {
		t.Fatalf("Go ValidateSettings failed to flag attribution: true; got %v", issues)
	}
	attrRaw, _ := json.Marshal(&attrReq)
	attrPrep, err := engine.PrepareRunConfig(attrRaw)
	if err != nil {
		t.Fatalf("PrepareRunConfig(attr): %v", err)
	}
	if err, out := runDryRun(t, attrPrep.EngineJSON); err == nil {
		t.Fatalf("expected rips-engine to reject attribution: true, but succeeded:\n%s", out)
	} else if !strings.Contains(out, `"type":"validation_error"`) || !strings.Contains(out, "attribution: true") {
		t.Fatalf("expected validation_error naming attribution: true, got:\n%s", out)
	}

	// 4. Deliberately failing example C: invalid unit (`audit.sample_rate: 5.0` instead of `0.05`).
	badUnitJSON := []byte(`{
		"owner": "cfg02-unit",
		"projection_date": "2026-01-01",
		"products": ["ul_starter"],
		"contract_file": "inforce/starter_policies.csv",
		"projection_months": 1,
		"audit": { "sample_rate": 5.0 }
	}`)
	var unitReq CreateJobRequest
	_ = json.Unmarshal(badUnitJSON, &unitReq)
	if issues := unitReq.ValidateSettings(); len(issues) == 0 || !strings.Contains(issues[0], "audit.sample_rate") {
		t.Fatalf("Go ValidateSettings failed to flag audit.sample_rate=5.0; got %v", issues)
	}
	if err, out := runDryRun(t, badUnitJSON); err == nil {
		t.Fatalf("expected rips-engine to reject audit.sample_rate=5.0, but succeeded:\n%s", out)
	} else if !strings.Contains(out, "audit.sample_rate") {
		t.Fatalf("expected validation_error naming audit.sample_rate, got:\n%s", out)
	}

	// 5. Historical stored job blob remains readable while InspectStoredRunConfig flags irreproducible settings.
	legacyStoredBlob := json.RawMessage(`{
		"owner": "historical-user",
		"projection_date": "2025-01-01",
		"contract_file": "contracts/ul.csv",
		"attribution": true,
		"retired_v0_flag": "old"
	}`)
	var readable CreateJobRequest
	if err := json.Unmarshal(legacyStoredBlob, &readable); err != nil {
		t.Fatalf("lenient read of historical stored job must succeed: %v", err)
	}
	if readable.Owner != "historical-user" || !readable.Attribution {
		t.Fatalf("unexpected decoded historical job: %+v", readable)
	}
	flagged := engine.InspectStoredRunConfig(legacyStoredBlob)
	if len(flagged) < 2 {
		t.Fatalf("expected both unknown key and attribution: true flagged, got %v", flagged)
	}
	joined := strings.Join(flagged, " | ")
	if !strings.Contains(joined, "retired_v0_flag") || !strings.Contains(joined, "attribution: true") {
		t.Fatalf("expected flagged list to identify retired_v0_flag and attribution: true, got: %s", joined)
	}
}
