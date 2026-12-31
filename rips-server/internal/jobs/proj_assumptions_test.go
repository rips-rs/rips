package jobs

import (
	"testing"
)

// TestToEngineConfigProjectionAssumptions verifies that toEngineConfig
// passes ProjectionAssumptions from CreateJobRequest through to engine.RunConfig
// unchanged — both when set and when empty.
func TestToEngineConfigProjectionAssumptions(t *testing.T) {
	cases := []struct {
		name  string
		field string
	}{
		{"empty", ""},
		{"set", "projection-assumptions/conservative.toml"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := &CreateJobRequest{
				Owner:                 "tester",
				ProjectionDate:        "2025-12-31",
				ProjectionAssumptions: tc.field,
			}
			cfg := toEngineConfig(req)
			if cfg.ProjectionAssumptions != tc.field {
				t.Errorf("ProjectionAssumptions = %q, want %q", cfg.ProjectionAssumptions, tc.field)
			}
		})
	}
}
