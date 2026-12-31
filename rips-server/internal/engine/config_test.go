package engine

import (
	"encoding/json"
	"os"
	"testing"
)

// Regression: the Rust engine's RunConfig deserializer rejects unknown fields
// (`#[serde(deny_unknown_fields)]`). The Go-side RunConfig carries three
// orchestration-only fields (JobType, ScenarioDir, MaxScenarios) that select
// which engine subcommand the worker invokes and supply CLI args; they must
// never reach the engine's --config JSON, or every projection job fails with:
//
//	Invalid config JSON: unknown field `job_type`, expected one of …
//
// Symptom previously surfaced from the UI on every job submission.
func TestWriteTempFileStripsOrchestrationFields(t *testing.T) {
	maxScen := 100
	cfg := &RunConfig{
		JobType:          "projection",
		ScenarioDir:      "scenarios/airg-sample",
		MaxScenarios:     &maxScen,
		RunName:          "test-run",
		ProjectionDate:   "2025-01-01",
		ContractFile:     "contracts.csv",
		ProjectionMonths: IntPtr(12),
	}

	path, err := cfg.WriteTempFile("test-job-id")
	if err != nil {
		t.Fatalf("WriteTempFile: %v", err)
	}
	defer os.Remove(path)

	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("ReadFile: %v", err)
	}

	var decoded map[string]any
	if err := json.Unmarshal(data, &decoded); err != nil {
		t.Fatalf("Unmarshal: %v", err)
	}

	for _, stripped := range []string{"job_type", "scenario_dir", "max_scenarios"} {
		if _, present := decoded[stripped]; present {
			t.Errorf(
				"field %q must be stripped from engine config (Rust deny_unknown_fields rejects it); JSON: %s",
				stripped, string(data),
			)
		}
	}

	// Engine-relevant fields must survive the strip.
	for _, kept := range []string{"run_name", "projection_date", "contract_file", "projection_months"} {
		if _, present := decoded[kept]; !present {
			t.Errorf("engine-relevant field %q missing from JSON: %s", kept, string(data))
		}
	}

	// In-memory struct must be unchanged — strip operates on a copy.
	if cfg.JobType != "projection" || cfg.ScenarioDir == "" || cfg.MaxScenarios == nil {
		t.Errorf(
			"WriteTempFile mutated source struct: JobType=%q ScenarioDir=%q MaxScenarios=%v",
			cfg.JobType, cfg.ScenarioDir, cfg.MaxScenarios,
		)
	}
}

func TestValidateSettingsDecrementMode(t *testing.T) {
	zero := uint64(0)
	seed := uint64(451)
	cases := []struct {
		name    string
		mode    *DecrementModeConfig
		wantErr bool
	}{
		{name: "omitted", mode: nil, wantErr: false},
		{name: "expected_fractional_valid", mode: &DecrementModeConfig{Mode: "expected_fractional"}, wantErr: false},
		{name: "discrete_stochastic_seed_zero", mode: &DecrementModeConfig{Mode: "discrete_stochastic", Seed: &zero}, wantErr: false},
		{name: "discrete_stochastic_seed_451", mode: &DecrementModeConfig{Mode: "discrete_stochastic", Seed: &seed}, wantErr: false},
		{name: "expected_fractional_rejects_seed", mode: &DecrementModeConfig{Mode: "expected_fractional", Seed: &seed}, wantErr: true},
		{name: "discrete_stochastic_requires_seed", mode: &DecrementModeConfig{Mode: "discrete_stochastic"}, wantErr: true},
		{name: "unknown_mode_rejected", mode: &DecrementModeConfig{Mode: "bernoulli"}, wantErr: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cfg := &RunConfig{ProjectionDate: "2026-01-01", DecrementMode: tc.mode}
			issues := cfg.ValidateSettings()
			if tc.wantErr && len(issues) == 0 {
				t.Fatalf("expected validation issue for %s, got none", tc.name)
			}
			if !tc.wantErr && len(issues) > 0 {
				t.Fatalf("expected no validation issues for %s, got %v", tc.name, issues)
			}
		})
	}
}
