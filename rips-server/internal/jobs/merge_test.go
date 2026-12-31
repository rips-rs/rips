package jobs

import (
	"encoding/json"
	"reflect"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// baseRequest returns a minimally valid CreateJobRequest used as the
// merge target across the table tests.
func baseRequest() CreateJobRequest {
	return CreateJobRequest{
		Owner:               "test",
		ProjectionDate:      "2025-12-31",
		ContractFile:        "contracts/contracts.csv",
		ContractSource:      "csv",
		ProjectionMonths:    engine.IntPtr(120),
		AssetModel:          "simple",
		MortalityMultiplier: ptrF(1.0),
		Products:            []string{"a", "b"},
	}
}

func ptrF(v float64) *float64 { return &v }

func TestMerge_EmptyOverrides_ReturnsBase(t *testing.T) {
	base := baseRequest()
	got, err := MergeOverrides(base, map[string]any{})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if !reflect.DeepEqual(got, base) {
		t.Errorf("empty override should return base; got %+v", got)
	}
}

func TestMerge_ScalarReplace(t *testing.T) {
	base := baseRequest()
	got, err := MergeOverrides(base, map[string]any{
		"mortality_multiplier": 1.05,
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got.MortalityMultiplier == nil || *got.MortalityMultiplier != 1.05 {
		t.Errorf("expected mortality_multiplier 1.05, got %v", got.MortalityMultiplier)
	}
	// Other fields preserved.
	if got.Owner != base.Owner || got.ContractFile != base.ContractFile {
		t.Errorf("scalar replace changed unrelated fields: %+v", got)
	}
}

func TestMerge_ObjectRecurse(t *testing.T) {
	base := baseRequest()
	base.InnerLoop = &InnerLoopSpec{
		Frequency: "annual",
		Bases:     []string{"stat"},
	}
	got, err := MergeOverrides(base, map[string]any{
		"inner_loop": map[string]any{
			"frequency": "monthly",
		},
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got.InnerLoop == nil {
		t.Fatal("inner_loop should be preserved through merge")
	}
	if got.InnerLoop.Frequency != "monthly" {
		t.Errorf("expected frequency monthly, got %q", got.InnerLoop.Frequency)
	}
	if len(got.InnerLoop.Bases) != 1 || got.InnerLoop.Bases[0] != "stat" {
		t.Errorf("expected bases [stat] preserved, got %v", got.InnerLoop.Bases)
	}
}

func TestMerge_ArrayReplace_NotAppend(t *testing.T) {
	base := baseRequest() // base.Products == ["a", "b"]
	got, err := MergeOverrides(base, map[string]any{
		"products": []any{"c"},
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(got.Products) != 1 || got.Products[0] != "c" {
		t.Errorf("array should be replaced, not appended; got %v", got.Products)
	}
}

func TestMerge_NullRemoval(t *testing.T) {
	base := baseRequest()
	base.HoldingsFile = "inforce/holdings.csv"
	got, err := MergeOverrides(base, map[string]any{
		"holdings_file": nil,
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got.HoldingsFile != "" {
		t.Errorf("null override should remove holdings_file, got %q", got.HoldingsFile)
	}
}

func TestMerge_UnknownKeyRejected(t *testing.T) {
	base := baseRequest()
	// An unknown override key must error at submit. The old passthrough
	// behavior silently dropped the key at the typed round-trip, so the
	// engine ran the base config while the variant claimed otherwise.
	_, err := MergeOverrides(base, map[string]any{
		"future_unknown_field": true,
	})
	if err == nil {
		t.Fatal("unknown override key should be rejected")
	}
	if !strings.Contains(err.Error(), "future_unknown_field") {
		t.Errorf("error should name the offending key, got: %v", err)
	}
}

func TestMerge_RawMessageFieldMergePatch(t *testing.T) {
	// Engine-passthrough sections (json.RawMessage) must behave like any
	// other object under merge-patch: overrides recurse into them, and
	// untouched sections survive the round-trip byte-equivalently.
	base := baseRequest()
	base.Reinvestment = json.RawMessage(`{"naer_tolerance":0.0025,"phny":{"net_spread":0.03}}`)
	base.ErrorThresholds = json.RawMessage(`{"nlg_failure":0.1}`)

	got, err := MergeOverrides(base, map[string]any{
		"reinvestment": map[string]any{"naer_tolerance": 0.005},
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}

	var reinvest map[string]any
	if err := json.Unmarshal(got.Reinvestment, &reinvest); err != nil {
		t.Fatalf("merged reinvestment is not valid JSON: %v", err)
	}
	if reinvest["naer_tolerance"] != 0.005 {
		t.Errorf("override should recurse into RawMessage section, got %v", reinvest["naer_tolerance"])
	}
	if _, ok := reinvest["phny"]; !ok {
		t.Error("sibling key inside RawMessage section should survive the merge")
	}

	var thresholds map[string]any
	if err := json.Unmarshal(got.ErrorThresholds, &thresholds); err != nil {
		t.Fatalf("untouched error_thresholds is not valid JSON: %v", err)
	}
	if thresholds["nlg_failure"] != 0.1 {
		t.Errorf("untouched RawMessage section should survive, got %v", thresholds["nlg_failure"])
	}
}

func TestMerge_TypeMismatch_OverrideWins(t *testing.T) {
	// design.md §5: type mismatch — override wins. inner_loop is an
	// object in base; here override replaces with a scalar. Because
	// the result must round-trip through CreateJobRequest, an object
	// → string mismatch on a typed field becomes an unmarshal error.
	// MERGE-7: error returned (variant resolution fails).
	base := baseRequest()
	base.InnerLoop = &InnerLoopSpec{Frequency: "annual"}
	_, err := MergeOverrides(base, map[string]any{
		"inner_loop": "none",
	})
	if err == nil {
		t.Fatal("expected error from object→string mismatch on typed field")
	}
}

func TestMerge_VariantIsolation(t *testing.T) {
	base := baseRequest()
	v1 := map[string]any{"mortality_multiplier": 1.05}
	v2 := map[string]any{"mortality_multiplier": 0.95}

	r1, err := MergeOverrides(base, v1)
	if err != nil {
		t.Fatalf("v1 merge: %v", err)
	}
	r2, err := MergeOverrides(base, v2)
	if err != nil {
		t.Fatalf("v2 merge: %v", err)
	}
	if r1.MortalityMultiplier == nil || *r1.MortalityMultiplier != 1.05 {
		t.Errorf("v1 polluted: %v", r1.MortalityMultiplier)
	}
	if r2.MortalityMultiplier == nil || *r2.MortalityMultiplier != 0.95 {
		t.Errorf("v2 polluted: %v", r2.MortalityMultiplier)
	}
	if base.MortalityMultiplier == nil || *base.MortalityMultiplier != 1.0 {
		t.Errorf("base mutated by merge: %v", base.MortalityMultiplier)
	}
}

func TestMerge_FiveVariantBatch(t *testing.T) {
	base := baseRequest()
	values := []float64{0.9, 0.95, 1.0, 1.05, 1.1}
	results := make([]CreateJobRequest, len(values))
	for i, v := range values {
		got, err := MergeOverrides(base, map[string]any{"mortality_multiplier": v})
		if err != nil {
			t.Fatalf("variant %d: %v", i, err)
		}
		results[i] = got
	}
	for i, v := range values {
		if results[i].MortalityMultiplier == nil || *results[i].MortalityMultiplier != v {
			t.Errorf("variant %d: expected %v, got %v", i, v, results[i].MortalityMultiplier)
		}
	}
	if base.MortalityMultiplier == nil || *base.MortalityMultiplier != 1.0 {
		t.Errorf("base mutated by 5-variant batch: %v", base.MortalityMultiplier)
	}
}

func TestMerge_DepthCap_NoPanic(t *testing.T) {
	// Build a 40-level nested override under an absent RawMessage field; RFC 7396
	// recurses into absent-parent objects to strip nested nulls, so mergePatch
	// returns a maximum-depth error without panicking (while shallow nesting passes).
	buildNested := func(depth int) map[string]any {
		deep := map[string]any{}
		cur := deep
		for i := 0; i < depth; i++ {
			next := map[string]any{}
			cur["nested"] = next
			cur = next
		}
		cur["leaf"] = "value"
		return map[string]any{"reinvestment": deep}
	}

	if _, err := MergeOverrides(baseRequest(), buildNested(4)); err != nil {
		t.Fatalf("shallow override under absent parent should succeed: %v", err)
	}
	if _, err := MergeOverrides(baseRequest(), buildNested(40)); err == nil || !strings.Contains(err.Error(), "maximum depth") {
		t.Fatalf("40-level override should return maximum depth error without panic, got: %v", err)
	}
}

func TestMerge_RecursiveDepthExceededReturnsError(t *testing.T) {
	// When both base and overrides nest past maxMergeDepth (32), MergeOverrides
	// must fail loudly rather than silently dropping deeper override keys.
	buildNested := func(depth int, leaf string) map[string]any {
		root := map[string]any{}
		cur := root
		for i := 0; i < depth; i++ {
			next := map[string]any{}
			cur["n"] = next
			cur = next
		}
		cur["leaf"] = leaf
		return root
	}

	baseNested, err := json.Marshal(buildNested(maxMergeDepth+4, "base"))
	if err != nil {
		t.Fatalf("marshal base nested: %v", err)
	}
	base := baseRequest()
	base.Reinvestment = baseNested

	override := map[string]any{"reinvestment": buildNested(maxMergeDepth+4, "override")}
	_, err = MergeOverrides(base, override)
	if err == nil {
		t.Fatalf("expected error when recursive merge exceeds maxMergeDepth=%d", maxMergeDepth)
	}
	if !strings.Contains(err.Error(), "maximum depth") {
		t.Errorf("error = %q, want mention of maximum depth", err.Error())
	}
}

func TestMerge_ComplexOverride_RoundTripsToValidConfig(t *testing.T) {
	// Sanity check: a realistic sensitivity override (rate shock + mortality)
	// produces a CreateJobRequest that re-marshals identically — proves the
	// merge result survives a typed unmarshal cleanly.
	base := baseRequest()
	overrides := map[string]any{
		"mortality_multiplier": 1.10,
		"projection_months":    240,
	}
	got, err := MergeOverrides(base, overrides)
	if err != nil {
		t.Fatalf("merge: %v", err)
	}
	if got.ProjectionMonths == nil || *got.ProjectionMonths != 240 {
		t.Errorf("projection_months not applied: %v", got.ProjectionMonths)
	}
	// Re-marshal/unmarshal must not error.
	b, err := json.Marshal(got)
	if err != nil {
		t.Fatalf("re-marshal: %v", err)
	}
	var rt CreateJobRequest
	if err := json.Unmarshal(b, &rt); err != nil {
		t.Fatalf("re-unmarshal: %v", err)
	}
}

func TestMerge_UnknownNullKeyRejectedBeforeDeletion(t *testing.T) {
	cases := []struct {
		name      string
		base      func() CreateJobRequest
		overrides map[string]any
		wantKey   string
	}{
		{
			name:      "top-level unknown null key",
			base:      baseRequest,
			overrides: map[string]any{"future_unknown_field": nil},
			wantKey:   "future_unknown_field",
		},
		{
			name:      "nested inner_loop typo with nil parent",
			base:      baseRequest,
			overrides: map[string]any{"inner_loop": map[string]any{"typo": nil}},
			wantKey:   "inner_loop.typo",
		},
		{
			name: "nested tracestore typo with non-nil parent",
			base: func() CreateJobRequest {
				b := baseRequest()
				b.Tracestore = engine.DefaultServerTracestore()
				return b
			},
			overrides: map[string]any{"tracestore": map[string]any{"write_monthly_peroids": nil}},
			wantKey:   "tracestore.write_monthly_peroids",
		},
		{
			name:      "nested direction_change_detection threshold typo",
			base:      baseRequest,
			overrides: map[string]any{"direction_change_detection": map[string]any{"thresholds": map[string]any{"bogus": nil}}},
			wantKey:   "direction_change_detection.thresholds.bogus",
		},
		{
			name:      "nested audit typo",
			base:      baseRequest,
			overrides: map[string]any{"audit": map[string]any{"bogus": nil}},
			wantKey:   "audit.bogus",
		},
		{
			name:      "nested decrement_mode typo",
			base:      baseRequest,
			overrides: map[string]any{"decrement_mode": map[string]any{"bogus": nil}},
			wantKey:   "decrement_mode.bogus",
		},
		{
			name:      "nested rate_shock typo",
			base:      baseRequest,
			overrides: map[string]any{"rate_shock": map[string]any{"bogus": nil}},
			wantKey:   "rate_shock.bogus",
		},
		{
			name:      "nested dirsa typo",
			base:      baseRequest,
			overrides: map[string]any{"dirsa": map[string]any{"bogus": nil}},
			wantKey:   "dirsa.bogus",
		},
		{
			name:      "invalid null key on uint-keyed rate_shock.shifts map",
			base:      baseRequest,
			overrides: map[string]any{"rate_shock": map[string]any{"shifts": map[string]any{"not_a_tenor": nil}}},
			wantKey:   "rate_shock.shifts.not_a_tenor",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := MergeOverrides(tc.base(), tc.overrides)
			if err == nil {
				t.Fatalf("expected error for %s, got nil", tc.wantKey)
			}
			if !strings.Contains(err.Error(), tc.wantKey) {
				t.Errorf("error %q should mention %q", err.Error(), tc.wantKey)
			}
		})
	}
}

func TestMerge_KnownNullDeletionsAllowed(t *testing.T) {
	rc := 0.05
	mu := uint32(6)
	seed := uint64(451)
	base := baseRequest()
	base.HoldingsFile = "inforce/holdings.csv"
	base.UseGpu = engine.BoolPtr(true)
	base.Tracestore = engine.DefaultServerTracestore()
	base.DirectionChangeDetection = &engine.DirectionChangeDetectionSpec{
		Enabled:    engine.BoolPtr(false),
		Thresholds: &engine.DirectionChangeThresholdsConfig{ReserveChange: &rc},
	}
	base.InnerLoop = &InnerLoopSpec{Frequency: "annual", MonthlyUntil: &mu}
	base.DecrementMode = &engine.DecrementModeConfig{Mode: "discrete_stochastic", Seed: &seed}
	base.BasisOverrides = map[string]string{"statutory": "stat_v2"}
	base.ValuationElections = map[string]string{"vm20_2027_transition": "prospective_only"}
	base.RateShock = &engine.TreasuryRateShock{Label: "up", Shifts: map[uint32]float64{60: 0.005, 120: 0.01}}
	base.Reinvestment = json.RawMessage(`{"naer_tolerance":0.0025,"minimum_cash":1000}`)

	got, err := MergeOverrides(base, map[string]any{
		"holdings_file": nil,
		"use_gpu":       nil,
		"tracestore":    map[string]any{"write_monthly_periods": nil},
		"direction_change_detection": map[string]any{
			"enabled":    nil,
			"thresholds": map[string]any{"reserve_change": nil},
		},
		"inner_loop":          map[string]any{"monthly_until": nil},
		"decrement_mode":      map[string]any{"seed": nil},
		"basis_overrides":     map[string]any{"statutory": nil},
		"valuation_elections": map[string]any{"vm20_2027_transition": nil},
		"rate_shock":          map[string]any{"shifts": map[string]any{"120": nil}},
		"reinvestment":        map[string]any{"naer_tolerance": nil},
	})
	if err != nil {
		t.Fatalf("valid null deletions failed: %v", err)
	}
	if got.HoldingsFile != "" || got.UseGpu != nil {
		t.Errorf("top-level nulls not cleared: holdings_file=%q use_gpu=%v", got.HoldingsFile, got.UseGpu)
	}
	if got.Tracestore == nil || got.Tracestore.WriteMonthlyPeriods != nil {
		t.Errorf("tracestore.write_monthly_periods not cleared: %+v", got.Tracestore)
	}
	if got.DirectionChangeDetection == nil || got.DirectionChangeDetection.Enabled != nil {
		t.Errorf("direction_change_detection.enabled not cleared: %+v", got.DirectionChangeDetection)
	}
	if got.DirectionChangeDetection.Thresholds == nil || got.DirectionChangeDetection.Thresholds.ReserveChange != nil {
		t.Errorf("direction_change_detection.thresholds.reserve_change not cleared: %+v", got.DirectionChangeDetection.Thresholds)
	}
	if got.InnerLoop == nil || got.InnerLoop.MonthlyUntil != nil {
		t.Errorf("inner_loop.monthly_until not cleared: %+v", got.InnerLoop)
	}
	if got.DecrementMode == nil || got.DecrementMode.Seed != nil {
		t.Errorf("decrement_mode.seed not cleared: %+v", got.DecrementMode)
	}
	if _, ok := got.BasisOverrides["statutory"]; ok {
		t.Errorf("basis_overrides.statutory not deleted: %v", got.BasisOverrides)
	}
	if _, ok := got.ValuationElections["vm20_2027_transition"]; ok {
		t.Errorf("valuation_elections.vm20_2027_transition not deleted: %v", got.ValuationElections)
	}
	if _, ok := got.RateShock.Shifts[120]; ok || got.RateShock.Shifts[60] != 0.005 {
		t.Errorf("rate_shock.shifts deletion unexpected: %v", got.RateShock.Shifts)
	}
	var reinvest map[string]any
	if err := json.Unmarshal(got.Reinvestment, &reinvest); err != nil {
		t.Fatalf("unmarshal reinvestment: %v", err)
	}
	if _, ok := reinvest["naer_tolerance"]; ok || reinvest["minimum_cash"] != float64(1000) {
		t.Errorf("reinvestment null deletion unexpected: %v", reinvest)
	}
}

func TestMerge_AbsentParentStripsNestedNulls(t *testing.T) {
	// RFC 7396: object patches against absent/nil parents must recurse into a fresh
	// object so nested null entries are deleted instead of becoming Go zero values.
	got, err := MergeOverrides(CreateJobRequest{}, map[string]any{
		"rate_shock": map[string]any{
			"label": "up",
			"shifts": map[string]any{
				"120":        0.01,
				"60":         nil,
				"4294967295": nil,
			},
		},
		"basis_overrides": map[string]any{
			"statutory": "stat_v1",
			"gaap":      nil,
		},
		"reinvestment": map[string]any{
			"naer_tolerance": 0.005,
			"dropped":        nil,
		},
	})
	if err != nil {
		t.Fatalf("MergeOverrides(absent parents): %v", err)
	}
	if got.RateShock == nil || !reflect.DeepEqual(got.RateShock.Shifts, map[uint32]float64{120: 0.01}) {
		t.Errorf("rate_shock.shifts = %+v, want map[120:0.01]", got.RateShock)
	}
	if !reflect.DeepEqual(got.BasisOverrides, map[string]string{"statutory": "stat_v1"}) {
		t.Errorf("basis_overrides = %v, want map[statutory:stat_v1]", got.BasisOverrides)
	}
	var reinvest map[string]any
	if err := json.Unmarshal(got.Reinvestment, &reinvest); err != nil {
		t.Fatalf("unmarshal reinvestment: %v", err)
	}
	if _, ok := reinvest["dropped"]; ok || reinvest["naer_tolerance"] != 0.005 {
		t.Errorf("reinvestment = %v, want naer_tolerance=0.005 without dropped", reinvest)
	}

	// uint32 overflow and negative shift keys must fail loudly.
	for _, badKey := range []string{"4294967296", "-1"} {
		_, err := MergeOverrides(CreateJobRequest{}, map[string]any{
			"rate_shock": map[string]any{"shifts": map[string]any{badKey: nil}},
		})
		if err == nil || !strings.Contains(err.Error(), badKey) {
			t.Errorf("expected error mentioning %q, got %v", badKey, err)
		}
	}
}
