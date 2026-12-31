package engine

import (
	"encoding/json"
	"strings"
	"testing"
)

// TestDisabledServerTracestore_SerializesExplicitFalse is the regression guard
// for the omitempty fix. The Rust side defaults each write flag to true
// (#[serde(default = "default_true")]), so an omitted false would be silently
// flipped back to true and the opt-out would write the tables anyway. The three
// write flags MUST serialize their explicit false.
func TestDisabledServerTracestore_SerializesExplicitFalse(t *testing.T) {
	b, err := json.Marshal(DisabledServerTracestore())
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	js := string(b)
	for _, want := range []string{
		`"write_monthly_periods":false`,
		`"write_reserve_breakdowns":false`,
		`"write_block_asset_monthly":false`,
		`"write_block_liability_monthly":false`,
		`"write_block_scenario_reserve":false`,
		`"audit_source":"trace"`,
	} {
		if !strings.Contains(js, want) {
			t.Errorf("opt-out JSON missing %s\n got: %s", want, js)
		}
	}
}

func TestDefaultServerTracestore_SerializesOn(t *testing.T) {
	b, err := json.Marshal(DefaultServerTracestore())
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	js := string(b)
	for _, want := range []string{
		`"write_monthly_periods":true`,
		`"write_reserve_breakdowns":true`,
		`"write_block_asset_monthly":true`,
		`"write_block_liability_monthly":true`,
		`"write_block_scenario_reserve":true`,
		`"audit_source":"clickhouse"`,
	} {
		if !strings.Contains(js, want) {
			t.Errorf("default JSON missing %s\n got: %s", want, js)
		}
	}
	// calculation_trace stays opt-in and omitempty — absent when false.
	if strings.Contains(js, "write_calculation_trace") {
		t.Errorf("calculation_trace should be omitted when false, got: %s", js)
	}
}
