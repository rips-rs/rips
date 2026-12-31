package jobs

import (
	"encoding/json"
	"testing"
)

func TestParseRunSetTOML_Valid(t *testing.T) {
	src := `
name = "mortality-sensitivity"

[base]
run_name        = "2026Q2 base"
owner           = "actuary"
projection_date = "2026-06-30"
products        = ["GUL3", "GUL5"]
contract_file   = "inforce.csv"
projection_months = 120

[[variant]]
name = "mort +5%"
mortality_multiplier = 1.05

[[variant]]
name = "lapse -10%"
lapse_scale = 0.90
`
	req, err := ParseRunSetTOML([]byte(src))
	if err != nil {
		t.Fatalf("ParseRunSetTOML: %v", err)
	}

	if req.Name != "mortality-sensitivity" {
		t.Errorf("name = %q, want mortality-sensitivity", req.Name)
	}
	if req.Base.RunName != "2026Q2 base" {
		t.Errorf("base.run_name = %q, want %q", req.Base.RunName, "2026Q2 base")
	}
	if req.Base.Owner != "actuary" {
		t.Errorf("base.owner = %q, want actuary", req.Base.Owner)
	}
	if req.Base.ProjectionMonths == nil || *req.Base.ProjectionMonths != 120 {
		t.Errorf("base.projection_months = %v, want 120", req.Base.ProjectionMonths)
	}
	if len(req.Base.Products) != 2 || req.Base.Products[0] != "GUL3" {
		t.Errorf("base.products = %v, want [GUL3 GUL5]", req.Base.Products)
	}

	if len(req.Variants) != 2 {
		t.Fatalf("got %d variants, want 2", len(req.Variants))
	}
	if req.Variants[0].Name != "mort +5%" {
		t.Errorf("variant[0].name = %q", req.Variants[0].Name)
	}
	// `name` must not leak into the override map.
	if _, present := req.Variants[0].Overrides["name"]; present {
		t.Errorf("variant[0] overrides leaked the name key: %v", req.Variants[0].Overrides)
	}
	if got := req.Variants[0].Overrides["mortality_multiplier"]; got != 1.05 {
		t.Errorf("variant[0] mortality_multiplier override = %v (%T), want 1.05", got, got)
	}
	if got := req.Variants[1].Overrides["lapse_scale"]; got != 0.90 {
		t.Errorf("variant[1] lapse_scale override = %v, want 0.90", got)
	}
}

// TestParseRunSetTOML_MergesThroughPipeline proves the parsed request feeds the
// existing MergeOverrides merge cleanly — a variant override lands on the
// resolved per-job config and the base value survives where not overridden.
func TestParseRunSetTOML_MergesThroughPipeline(t *testing.T) {
	src := `
name = "sweep"

[base]
run_name        = "base"
owner           = "actuary"
projection_date = "2026-06-30"
contract_file   = "inforce.csv"

[[variant]]
name = "mort +5%"
mortality_multiplier = 1.05
`
	req, err := ParseRunSetTOML([]byte(src))
	if err != nil {
		t.Fatalf("ParseRunSetTOML: %v", err)
	}

	merged, err := MergeOverrides(req.Base, req.Variants[0].Overrides)
	if err != nil {
		t.Fatalf("MergeOverrides: %v", err)
	}
	if merged.MortalityMultiplier == nil {
		t.Fatal("merged mortality_multiplier is nil; override did not apply")
	}
	if *merged.MortalityMultiplier != 1.05 {
		t.Errorf("merged mortality_multiplier = %v, want 1.05", *merged.MortalityMultiplier)
	}
	if merged.ContractFile != "inforce.csv" {
		t.Errorf("base contract_file lost in merge: %q", merged.ContractFile)
	}
}

func TestParseRunSetTOML_Errors(t *testing.T) {
	cases := []struct {
		name string
		src  string
	}{
		{"malformed toml", `name = "x" [base`},
		{"missing base", `name = "x"` + "\n[[variant]]\nname = \"v\"\n"},
		{"base not a table", `name = "x"` + "\nbase = \"oops\"\n[[variant]]\nname = \"v\"\n"},
		{"missing variants", `name = "x"` + "\n[base]\nowner = \"a\"\n"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := ParseRunSetTOML([]byte(tc.src)); err == nil {
				t.Errorf("expected error, got nil")
			}
		})
	}
}

func TestParseRunSetTOML_InnerLoopGpvadRoundTripAndMerge(t *testing.T) {
	src := `
name = "gpvad-sweep"

[base]
run_name        = "base"
owner           = "actuary"
projection_date = "2026-06-30"
contract_file   = "inforce.csv"

[base.inner_loop]
frequency     = "annual"
monthly_until = 6
bases         = ["statutory"]

[base.inner_loop.gpvad]
enabled              = true
outer_firing         = false
starting_asset_basis = "explicit"
allocation_basis     = "account_value"

[[variant]]
name = "outer-firing-on"
inner_loop = { gpvad = { outer_firing = true } }
`
	req, err := ParseRunSetTOML([]byte(src))
	if err != nil {
		t.Fatalf("ParseRunSetTOML: %v", err)
	}
	if req.Base.InnerLoop == nil || len(req.Base.InnerLoop.Gpvad) == 0 {
		t.Fatalf("base inner_loop.gpvad missing after ParseRunSetTOML: %+v", req.Base.InnerLoop)
	}

	merged, err := MergeOverrides(req.Base, req.Variants[0].Overrides)
	if err != nil {
		t.Fatalf("MergeOverrides: %v", err)
	}
	cfg := toEngineConfig(&merged)
	if cfg.InnerLoop == nil || len(cfg.InnerLoop.Gpvad) == 0 {
		t.Fatalf("inner_loop.gpvad dropped by toEngineConfig: %+v", cfg.InnerLoop)
	}

	var gpvad map[string]any
	if err := json.Unmarshal(cfg.InnerLoop.Gpvad, &gpvad); err != nil {
		t.Fatalf("unmarshal gpvad: %v", err)
	}
	if gpvad["outer_firing"] != true {
		t.Errorf("gpvad.outer_firing = %v, want true", gpvad["outer_firing"])
	}
	if gpvad["allocation_basis"] != "account_value" {
		t.Errorf("gpvad.allocation_basis = %v, want account_value", gpvad["allocation_basis"])
	}
}
