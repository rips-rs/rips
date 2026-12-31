package jobs

import (
	"encoding/json"
	"strings"
	"testing"
)

// TestToEngineConfigBundleSelection verifies the T-055 bundle-selection
// fields flow CreateJobRequest → engine.RunConfig and serialize with the
// exact JSON keys the Rust engine expects (outer_loop_assumption_bundle,
// basis_overrides). The default case must leave both keys ABSENT from the
// emitted config so the engine resolves product defaults (byte-identical to
// pre-T-055 behavior).
func TestToEngineConfigBundleSelection(t *testing.T) {
	t.Run("default omits both keys", func(t *testing.T) {
		req := &CreateJobRequest{Owner: "tester", ProjectionDate: "2025-12-31"}
		cfg := toEngineConfig(req)
		if cfg.OuterLoopAssumptionBundle != nil {
			t.Errorf("OuterLoopAssumptionBundle = %v, want nil", *cfg.OuterLoopAssumptionBundle)
		}
		if cfg.BasisOverrides != nil {
			t.Errorf("BasisOverrides = %v, want nil", cfg.BasisOverrides)
		}
		b, err := json.Marshal(cfg)
		if err != nil {
			t.Fatalf("marshal: %v", err)
		}
		for _, key := range []string{"outer_loop_assumption_bundle", "basis_overrides", "valuation_elections"} {
			if strings.Contains(string(b), key) {
				t.Errorf("emitted config unexpectedly contains %q: %s", key, b)
			}
		}
	})

	t.Run("selected populates both keys", func(t *testing.T) {
		bundle := "ul_standard_best_estimate_2025Q1"
		req := &CreateJobRequest{
			Owner:                     "tester",
			ProjectionDate:            "2025-12-31",
			OuterLoopAssumptionBundle: &bundle,
			BasisOverrides:            map[string]string{"statutory": "ul_standard_statutory_2025Q1"},
			ValuationElections:        map[string]string{"vm20_2027_transition": "retrospective_all"},
		}
		cfg := toEngineConfig(req)
		if cfg.OuterLoopAssumptionBundle == nil || *cfg.OuterLoopAssumptionBundle != bundle {
			t.Errorf("OuterLoopAssumptionBundle = %v, want %q", cfg.OuterLoopAssumptionBundle, bundle)
		}
		if cfg.BasisOverrides["statutory"] != "ul_standard_statutory_2025Q1" {
			t.Errorf("BasisOverrides[statutory] = %q, want ul_standard_statutory_2025Q1", cfg.BasisOverrides["statutory"])
		}
		if cfg.ValuationElections["vm20_2027_transition"] != "retrospective_all" {
			t.Errorf("ValuationElections[vm20_2027_transition] = %q, want retrospective_all", cfg.ValuationElections["vm20_2027_transition"])
		}
		b, err := json.Marshal(cfg)
		if err != nil {
			t.Fatalf("marshal: %v", err)
		}
		for _, want := range []string{
			`"outer_loop_assumption_bundle":"ul_standard_best_estimate_2025Q1"`,
			`"basis_overrides":{"statutory":"ul_standard_statutory_2025Q1"}`,
			`"valuation_elections":{"vm20_2027_transition":"retrospective_all"}`,
		} {
			if !strings.Contains(string(b), want) {
				t.Errorf("emitted config missing %q: %s", want, b)
			}
		}
	})

	t.Run("validate settings rejects blank valuation_elections key or value", func(t *testing.T) {
		badVal := &CreateJobRequest{
			ProjectionDate:     "2025-12-31",
			ValuationElections: map[string]string{"vm20_2027_transition": "  "},
		}
		issues := badVal.ValidateSettings()
		if len(issues) != 1 || !strings.Contains(issues[0], "valuation_elections.vm20_2027_transition") {
			t.Fatalf("ValidateSettings(badVal) = %v, want valuation_elections.vm20_2027_transition error", issues)
		}
	})
}
