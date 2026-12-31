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

// loadRunConfigGolden reads tests/golden/run_config_full.json from the repo
// root. The golden is the shared Go↔Rust contract fixture: the Rust test
// run_config_golden_is_exhaustive (src/engine.rs) proves every key is a real
// RunConfig field and that the golden covers all of them; the test below
// proves the Go server round-trips every key unchanged from intake to the
// engine's --config file. A drift on either side fails one of the pair.
func loadRunConfigGolden(t *testing.T) []byte {
	t.Helper()
	_, thisFile, _, _ := runtime.Caller(0)
	root := filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
	golden, err := os.ReadFile(filepath.Join(root, "tests", "golden", "run_config_full.json"))
	if err != nil {
		t.Fatalf("read golden: %v", err)
	}
	return golden
}

func TestRunConfigGoldenRoundTrip(t *testing.T) {
	golden := loadRunConfigGolden(t)

	// 1. Strict intake decode — the same decode POST /api/jobs performs.
	// Every golden key must be a CreateJobRequest field.
	var req CreateJobRequest
	dec := json.NewDecoder(bytes.NewReader(golden))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&req); err != nil {
		t.Fatalf("strict decode of golden into CreateJobRequest: %v", err)
	}

	// 2. Storage round-trip — Store.CreateJob marshals the typed struct;
	// executeJob unmarshals it back.
	stored, err := json.Marshal(&req)
	if err != nil {
		t.Fatalf("storage marshal: %v", err)
	}
	var reloaded CreateJobRequest
	if err := json.Unmarshal(stored, &reloaded); err != nil {
		t.Fatalf("storage unmarshal: %v", err)
	}

	// 3. Local dispatch — toEngineConfig then WriteTempFile, exactly the
	// path Runner.Run feeds to the engine binary.
	cfg := toEngineConfig(&reloaded)
	tmpPath, err := cfg.WriteTempFile("golden-round-trip-test")
	if err != nil {
		t.Fatalf("WriteTempFile: %v", err)
	}
	defer func() { _ = os.Remove(tmpPath) }()

	emittedBytes, err := os.ReadFile(tmpPath)
	if err != nil {
		t.Fatalf("read emitted config: %v", err)
	}

	var want, got map[string]any
	if err := json.Unmarshal(golden, &want); err != nil {
		t.Fatalf("parse golden as map: %v", err)
	}
	if err := json.Unmarshal(emittedBytes, &got); err != nil {
		t.Fatalf("parse emitted config as map: %v", err)
	}

	// The golden contains no orchestration-only keys (job_type, scenario_dir,
	// max_scenarios), so the emitted key set must equal the golden's exactly:
	// a missing key is the silent-drop drift this test exists to catch.
	for key, wantVal := range want {
		gotVal, ok := got[key]
		if !ok {
			t.Errorf("key %q dropped between intake and engine config", key)
			continue
		}
		if !reflect.DeepEqual(wantVal, gotVal) {
			t.Errorf("key %q altered in round-trip:\n  want: %v\n  got:  %v", key, wantVal, gotVal)
		}
	}
	for key := range got {
		if _, ok := want[key]; !ok {
			t.Errorf("emitted config carries key %q that the golden does not", key)
		}
	}
}

func TestRunConfigGoldenRejectsUnknownKey(t *testing.T) {
	golden := loadRunConfigGolden(t)

	var m map[string]any
	if err := json.Unmarshal(golden, &m); err != nil {
		t.Fatalf("parse golden: %v", err)
	}
	m["field_the_schema_does_not_have"] = true
	mutated, err := json.Marshal(m)
	if err != nil {
		t.Fatalf("re-marshal: %v", err)
	}

	var req CreateJobRequest
	dec := json.NewDecoder(bytes.NewReader(mutated))
	dec.DisallowUnknownFields()
	err = dec.Decode(&req)
	if err == nil {
		t.Fatal("strict decode should reject an unknown key")
	}
	if !strings.Contains(err.Error(), "field_the_schema_does_not_have") {
		t.Errorf("error should name the offending key, got: %v", err)
	}
}

// TestRunConfigPreservesExplicitZerosDefaultTrueAndU64Seeds verifies that
// explicit zero values on fields with non-zero Rust serde defaults, omitted
// default-true booleans (`direction_change_detection: {}`), and uint64 seeds
// above 2^53 survive intake -> storage -> toEngineConfig -> WriteTempFile
// unchanged (issue #486).
func TestRunConfigPreservesExplicitZerosDefaultTrueAndU64Seeds(t *testing.T) {
	input := `{
		"run_name": "zero-and-u64-test",
		"owner": "alice",
		"projection_date": "2026-01-01",
		"contract_file": "contracts/sample.csv",
		"premium_factor": 0.0,
		"credit_spread_grading_months": 0,
		"direction_change_detection": {},
		"audit": {
			"sample_rate": 0.05,
			"sample_seed": 9007199254740993
		},
		"inner_loop": {
			"frequency": "annual",
			"stochastic": {
				"num_scenarios": 100,
				"seed": 18446744073709551615
			}
		}
	}`

	var req CreateJobRequest
	dec := json.NewDecoder(bytes.NewReader([]byte(input)))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&req); err != nil {
		t.Fatalf("strict decode: %v", err)
	}

	stored, err := json.Marshal(&req)
	if err != nil {
		t.Fatalf("storage marshal: %v", err)
	}
	var reloaded CreateJobRequest
	if err := json.Unmarshal(stored, &reloaded); err != nil {
		t.Fatalf("storage unmarshal: %v", err)
	}

	cfg := toEngineConfig(&reloaded)
	tmpPath, err := cfg.WriteTempFile("zero-and-u64-test")
	if err != nil {
		t.Fatalf("WriteTempFile: %v", err)
	}
	defer func() { _ = os.Remove(tmpPath) }()

	emittedBytes, err := os.ReadFile(tmpPath)
	if err != nil {
		t.Fatalf("read emitted config: %v", err)
	}
	emittedStr := string(emittedBytes)

	var top map[string]json.RawMessage
	if err := json.Unmarshal(emittedBytes, &top); err != nil {
		t.Fatalf("unmarshal top: %v", err)
	}

	// Explicit 0.0 premium_factor must NOT be dropped (Rust default is 0.01).
	if raw, ok := top["premium_factor"]; !ok || strings.TrimSpace(string(raw)) != "0" {
		t.Errorf("premium_factor = %q (present=%v), want 0", string(raw), ok)
	}

	// Explicit 0 credit_spread_grading_months must NOT be dropped (Rust default is 60).
	if raw, ok := top["credit_spread_grading_months"]; !ok || strings.TrimSpace(string(raw)) != "0" {
		t.Errorf("credit_spread_grading_months = %q (present=%v), want 0", string(raw), ok)
	}

	// direction_change_detection: {} must NOT emit `"enabled": false` (Rust default is true).
	if raw, ok := top["direction_change_detection"]; !ok {
		t.Errorf("direction_change_detection missing")
	} else if strings.Contains(string(raw), `"enabled"`) {
		t.Errorf("direction_change_detection = %s, must omit enabled so Rust default_true applies", string(raw))
	}

	// uint64 seeds > 2^53 must survive exact without float64 precision loss.
	if !strings.Contains(emittedStr, "9007199254740993") {
		t.Errorf("audit.sample_seed 9007199254740993 lost precision in:\n%s", emittedStr)
	}
	if !strings.Contains(emittedStr, "18446744073709551615") {
		t.Errorf("inner_loop.stochastic.seed 18446744073709551615 lost precision in:\n%s", emittedStr)
	}

	// Explicit direction_change_detection.enabled = false MUST be emitted.
	falseInput := `{"projection_date":"2026-01-01","direction_change_detection":{"enabled":false}}`
	var falseReq CreateJobRequest
	if err := json.Unmarshal([]byte(falseInput), &falseReq); err != nil {
		t.Fatalf("decode falseInput: %v", err)
	}
	falsePath, err := toEngineConfig(&falseReq).WriteTempFile("dcd-false-test")
	if err != nil {
		t.Fatalf("WriteTempFile(false): %v", err)
	}
	defer func() { _ = os.Remove(falsePath) }()
	falseBytes, err := os.ReadFile(falsePath)
	if err != nil {
		t.Fatalf("read falseBytes: %v", err)
	}
	if !strings.Contains(string(falseBytes), `"enabled": false`) {
		t.Errorf("explicit enabled=false must be serialized, got:\n%s", string(falseBytes))
	}
}

func assertJSONTokens(t *testing.T, label, body string, present []string, absent []string) {
	t.Helper()
	for _, want := range present {
		if !strings.Contains(body, want) {
			t.Errorf("%s missing token %q:\n%s", label, want, body)
		}
	}
	for _, bad := range absent {
		if strings.Contains(body, bad) {
			t.Errorf("%s unexpectedly contains %q:\n%s", label, bad, body)
		}
	}
}

// TestRunConfigPresenceDefaultsSeedsAndNullDeletionAcrossIntakePaths verifies
// presence, explicit false/0, u64 seeds > 2^53, and strict null-key deletion
// across job, run-set, TOML, and real rips-engine dry-run paths (#853).
func TestRunConfigPresenceDefaultsSeedsAndNullDeletionAcrossIntakePaths(t *testing.T) {
	t.Run("job_path_omitted_explicit_false_zero_u64_seeds_and_unknown_null", func(t *testing.T) {
		raw := []byte(`{
			"owner": "alice",
			"projection_date": "2026-01-01",
			"contract_file": "contracts/golden_audit_nb.csv",
			"projection_months": 0,
			"parallel": false,
			"use_gpu": false,
			"premium_factor": 0.0,
			"credit_spread_grading_months": 0,
			"full_mechanics_horizon_months": 0,
			"direction_change_detection": {"enabled": false},
			"tracestore": {"write_monthly_periods": false, "write_calculation_trace": false},
			"inner_loop": {
				"frequency": "annual",
				"monthly_until": 0,
				"stochastic": {"num_scenarios": 10, "seed": 18446744073709551615}
			},
			"decrement_mode": {"mode": "discrete_stochastic", "seed": 0},
			"audit": {"sample_rate": 0.05, "sample_seed": 9007199254740993}
		}`)
		var req CreateJobRequest
		dec := json.NewDecoder(bytes.NewReader(raw))
		dec.DisallowUnknownFields()
		dec.UseNumber()
		if err := dec.Decode(&req); err != nil {
			t.Fatalf("strict decode: %v", err)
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
		assertJSONTokens(t, "job_prepare", string(prep.EngineJSON), []string{
			`"projection_months": 0`,
			`"parallel": false`,
			`"use_gpu": false`,
			`"premium_factor": 0`,
			`"credit_spread_grading_months": 0`,
			`"full_mechanics_horizon_months": 0`,
			`"enabled": false`,
			`"write_monthly_periods": false`,
			`"write_calculation_trace": false`,
			`"monthly_until": 0`,
			`"seed": 0`,
			`"sample_seed": 9007199254740993`,
			`"seed": 18446744073709551615`,
		}, []string{`"mortality_multiplier"`, `"lapse_scale"`, `"blocks_file"`})

		// Omitted parallel stays omitted on raw WriteTempFile and defaults to true in PrepareRunConfig.
		var minimal CreateJobRequest
		if err := json.Unmarshal([]byte(`{"projection_date":"2026-01-01"}`), &minimal); err != nil {
			t.Fatalf("unmarshal minimal: %v", err)
		}
		minPath, err := minimal.WriteTempFile("minimal-853")
		if err != nil {
			t.Fatalf("WriteTempFile: %v", err)
		}
		defer func() { _ = os.Remove(minPath) }()
		minEmitted, err := os.ReadFile(minPath)
		if err != nil {
			t.Fatalf("read minimal: %v", err)
		}
		assertJSONTokens(t, "job_minimal_tempfile", string(minEmitted), nil, []string{`"parallel"`, `"use_gpu"`, `"premium_factor"`})
		minPrep, err := engine.PrepareRunConfig(minEmitted)
		if err != nil {
			t.Fatalf("PrepareRunConfig(minimal): %v", err)
		}
		assertJSONTokens(t, "job_minimal_prepare", string(minPrep.EngineJSON), []string{`"parallel": true`}, []string{`"use_gpu"`, `"premium_factor"`})

		// Unknown key with null value rejected by strict job intake decode.
		var badReq CreateJobRequest
		badDec := json.NewDecoder(strings.NewReader(`{"projection_date":"2026-01-01","unknown_null_key":null}`))
		badDec.DisallowUnknownFields()
		if err := badDec.Decode(&badReq); err == nil || !strings.Contains(err.Error(), "unknown_null_key") {
			t.Fatalf("expected unknown_null_key error, got: %v", err)
		}
	})

	t.Run("runset_path_presence_zeros_seeds_and_null_keys", func(t *testing.T) {
		payload := `{
			"name": "presence-sweep",
			"base": {
				"owner": "alice",
				"projection_date": "2026-01-01",
				"contract_file": "contracts/golden_audit_nb.csv",
				"holdings_file": "inforce/holdings.csv",
				"projection_months": 12,
				"use_gpu": false,
				"audit": {"sample_rate": 0.05, "sample_seed": 9007199254740993},
				"tracestore": {"write_monthly_periods": false}
			},
			"variants": [
				{
					"name": "explicit-zero-false-and-null-reset",
					"overrides": {
						"projection_months": 0,
						"parallel": false,
						"premium_factor": 0,
						"credit_spread_grading_months": 0,
						"full_mechanics_horizon_months": 0,
						"holdings_file": null,
						"audit": {"sample_seed": 9007199254740995},
						"tracestore": {"write_monthly_periods": null},
						"decrement_mode": {"mode": "discrete_stochastic", "seed": 0}
					}
				},
				{"name": "bad-top-null", "overrides": {"bogus_top": null}},
				{"name": "bad-nested-null", "overrides": {"tracestore": {"write_monthly_peroids": null}}}
			]
		}`
		var rs CreateRunSetRequest
		dec := json.NewDecoder(strings.NewReader(payload))
		dec.DisallowUnknownFields()
		dec.UseNumber()
		if err := dec.Decode(&rs); err != nil {
			t.Fatalf("strict decode run-set: %v", err)
		}
		merged, err := MergeOverrides(rs.Base, rs.Variants[0].Overrides)
		if err != nil {
			t.Fatalf("MergeOverrides(valid): %v", err)
		}
		merged.NormalizeTracestore()
		raw, _ := json.Marshal(&merged)
		prep, err := engine.PrepareRunConfig(raw)
		if err != nil {
			t.Fatalf("PrepareRunConfig(runset): %v", err)
		}
		assertJSONTokens(t, "runset_merged", string(prep.EngineJSON), []string{
			`"projection_months": 0`,
			`"parallel": false`,
			`"use_gpu": false`,
			`"premium_factor": 0`,
			`"credit_spread_grading_months": 0`,
			`"full_mechanics_horizon_months": 0`,
			`"sample_seed": 9007199254740995`,
			`"write_monthly_periods": true`,
			`"seed": 0`,
		}, []string{`"holdings_file"`})

		if _, err := MergeOverrides(rs.Base, rs.Variants[1].Overrides); err == nil || !strings.Contains(err.Error(), "bogus_top") {
			t.Fatalf("expected bogus_top error, got: %v", err)
		}
		if _, err := MergeOverrides(rs.Base, rs.Variants[2].Overrides); err == nil || !strings.Contains(err.Error(), "tracestore.write_monthly_peroids") {
			t.Fatalf("expected tracestore.write_monthly_peroids error, got: %v", err)
		}
	})

	t.Run("toml_path_presence_zeros_seeds_and_strict_keys", func(t *testing.T) {
		tomlSrc := `
name = "toml-853"

[base]
owner = "alice"
projection_date = "2026-01-01"
contract_file = "contracts/golden_audit_nb.csv"
projection_months = 12
use_gpu = false
premium_factor = 0.0
credit_spread_grading_months = 0

[base.audit]
sample_rate = 0.05
sample_seed = 9007199254740993

[base.inner_loop]
frequency = "annual"
monthly_until = 0
[base.inner_loop.stochastic]
num_scenarios = 10
seed = 9007199254740997

[[variant]]
name = "override-seed-and-false"
parallel = false
decrement_mode = { mode = "discrete_stochastic", seed = 0 }
audit = { sample_seed = 9007199254740995 }
tracestore = { write_monthly_periods = false }
`
		rs, err := ParseRunSetTOML([]byte(tomlSrc))
		if err != nil {
			t.Fatalf("ParseRunSetTOML: %v", err)
		}
		if rs.Base.Audit == nil || rs.Base.Audit.SampleSeed != 9007199254740993 {
			t.Fatalf("base audit.sample_seed = %+v, want 9007199254740993", rs.Base.Audit)
		}
		merged, err := MergeOverrides(rs.Base, rs.Variants[0].Overrides)
		if err != nil {
			t.Fatalf("MergeOverrides(TOML): %v", err)
		}
		merged.NormalizeTracestore()
		raw, _ := json.Marshal(&merged)
		prep, err := engine.PrepareRunConfig(raw)
		if err != nil {
			t.Fatalf("PrepareRunConfig(TOML): %v", err)
		}
		assertJSONTokens(t, "toml_merged", string(prep.EngineJSON), []string{
			`"parallel": false`,
			`"use_gpu": false`,
			`"premium_factor": 0`,
			`"credit_spread_grading_months": 0`,
			`"monthly_until": 0`,
			`"seed": 0`,
			`"sample_seed": 9007199254740995`,
			`"seed": 9007199254740997`,
			`"write_monthly_periods": false`,
		}, []string{`"lapse_scale"`, `"mortality_multiplier"`})

		for _, tc := range []struct {
			src     string
			wantKey string
		}{
			{"name = \"x\"\nextra_top = true\n[base]\nprojection_date = \"2026-01-01\"\n[[variant]]\nname = \"v\"\n", "extra_top"},
			{"name = \"x\"\n[base]\nprojection_date = \"2026-01-01\"\nbogus_base = 1\n[[variant]]\nname = \"v\"\n", "bogus_base"},
		} {
			if _, err := ParseRunSetTOML([]byte(tc.src)); err == nil || !strings.Contains(err.Error(), tc.wantKey) {
				t.Errorf("ParseRunSetTOML(%s): expected error mentioning %q, got %v", tc.wantKey, tc.wantKey, err)
			}
		}
		badVar, err := ParseRunSetTOML([]byte("name = \"x\"\n[base]\nprojection_date = \"2026-01-01\"\n[[variant]]\nname = \"v\"\nbogus_var = 1\n"))
		if err != nil {
			t.Fatalf("ParseRunSetTOML(badVar): %v", err)
		}
		if _, err := MergeOverrides(badVar.Base, badVar.Variants[0].Overrides); err == nil || !strings.Contains(err.Error(), "bogus_var") {
			t.Fatalf("expected bogus_var error, got %v", err)
		}
	})

	t.Run("real_engine_dry_run_accepts_explicit_false_zero_and_u64_seed", func(t *testing.T) {
		bin := findEngineBinary(t)
		root := repoRootForJobsTests()
		raw := json.RawMessage(`{
			"owner": "alice",
			"projection_date": "2026-01-01",
			"products": ["ul_starter"],
			"contract_file": "inforce/starter_policies.csv",
			"projection_months": 1,
			"parallel": false,
			"use_gpu": false,
			"premium_factor": 0.0,
			"credit_spread_grading_months": 0,
			"direction_change_detection": {"enabled": false},
			"decrement_mode": {"mode": "discrete_stochastic", "seed": 0},
			"audit": {"sample_rate": 0.05, "sample_seed": 9007199254740993}
		}`)
		prep, err := engine.PrepareRunConfig(raw)
		if err != nil {
			t.Fatalf("PrepareRunConfig: %v", err)
		}
		outDir := t.TempDir()
		cfgPath := filepath.Join(outDir, "cfg.json")
		if err := os.WriteFile(cfgPath, prep.EngineJSON, 0o600); err != nil {
			t.Fatalf("write cfg: %v", err)
		}
		cmd := exec.Command(bin, "run", "--dry-run", "--config", cfgPath, "--data-dir", filepath.Join(root, "starter", "data"), "--output-dir", outDir)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("rips-engine dry-run failed: %v\n%s", err, string(out))
		}
	})
}
