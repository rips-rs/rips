package jobs

import (
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

func derefBool(p *bool) bool {
	return p != nil && *p
}

func TestNormalizeTracestore_FillsDefaultWhenNil(t *testing.T) {
	req := &CreateJobRequest{RunName: "x"}
	req.NormalizeTracestore()

	if req.Tracestore == nil {
		t.Fatal("Tracestore still nil after normalize")
	}
	if !derefBool(req.Tracestore.WriteMonthlyPeriods) ||
		!derefBool(req.Tracestore.WriteReserveBreakdowns) ||
		!derefBool(req.Tracestore.WriteBlockAssetMonthly) ||
		!derefBool(req.Tracestore.WriteBlockLiabilityMonthly) ||
		!derefBool(req.Tracestore.WriteBlockScenarioReserve) {
		t.Errorf("default should enable detail writes, got %+v", req.Tracestore)
	}
	if derefBool(req.Tracestore.WriteCalculationTrace) {
		t.Error("calculation_trace must stay opt-in (false) by default")
	}
	if req.Tracestore.AuditSource != "clickhouse" {
		t.Errorf("default audit_source = %q, want clickhouse", req.Tracestore.AuditSource)
	}
}

func TestNormalizeTracestore_PreservesExplicitOptOut(t *testing.T) {
	req := &CreateJobRequest{Tracestore: engine.DisabledServerTracestore()}
	req.NormalizeTracestore()

	if derefBool(req.Tracestore.WriteMonthlyPeriods) {
		t.Error("normalize overwrote an explicit opt-out")
	}
	if req.Tracestore.AuditSource != "trace" {
		t.Errorf("opt-out audit_source = %q, want trace", req.Tracestore.AuditSource)
	}
}

func TestNormalizeTracestore_PartialBlockFillsOnlyOmittedDefaults(t *testing.T) {
	// Regression (#628 PR 1A, #630 CFG-01): enabling only write_calculation_trace
	// must leave the five default-on write flags enabled, and explicitly disabling
	// write_monthly_periods must change only that switch.
	reqTraceOnly := &CreateJobRequest{
		Tracestore: &engine.TracestoreConfig{
			WriteCalculationTrace: engine.BoolPtr(true),
		},
	}
	reqTraceOnly.NormalizeTracestore()
	ts := reqTraceOnly.Tracestore
	if !derefBool(ts.WriteMonthlyPeriods) ||
		!derefBool(ts.WriteReserveBreakdowns) ||
		!derefBool(ts.WriteBlockAssetMonthly) ||
		!derefBool(ts.WriteBlockLiabilityMonthly) ||
		!derefBool(ts.WriteBlockScenarioReserve) ||
		!derefBool(ts.WriteCalculationTrace) {
		t.Fatalf("partial write_calculation_trace=true flipped default-on flags: %+v", ts)
	}
	if ts.AuditSource != "clickhouse" {
		t.Errorf("partial tracestore audit_source = %q, want clickhouse", ts.AuditSource)
	}

	reqDisableMonthly := &CreateJobRequest{
		Tracestore: &engine.TracestoreConfig{
			WriteMonthlyPeriods: engine.BoolPtr(false),
		},
	}
	reqDisableMonthly.NormalizeTracestore()
	ts2 := reqDisableMonthly.Tracestore
	if ts2.WriteMonthlyPeriods == nil || *ts2.WriteMonthlyPeriods {
		t.Fatalf("explicit write_monthly_periods=false must stay false: %+v", ts2)
	}
	if !derefBool(ts2.WriteReserveBreakdowns) ||
		!derefBool(ts2.WriteBlockAssetMonthly) ||
		!derefBool(ts2.WriteBlockLiabilityMonthly) ||
		!derefBool(ts2.WriteBlockScenarioReserve) {
		t.Fatalf("disabling write_monthly_periods must leave other 4 default-on flags true: %+v", ts2)
	}
	if derefBool(ts2.WriteCalculationTrace) {
		t.Fatalf("write_calculation_trace must remain off: %+v", ts2)
	}
}

// TestToEngineConfig_PassesTracestoreThrough proves the normalized block reaches
// the engine RunConfig that the worker writes to the engine's --config file.
func TestToEngineConfig_PassesTracestoreThrough(t *testing.T) {
	req := &CreateJobRequest{RunName: "x", Owner: "o"}
	req.NormalizeTracestore()

	cfg := toEngineConfig(req)
	if cfg.Tracestore == nil {
		t.Fatal("engine config Tracestore is nil")
	}
	if !derefBool(cfg.Tracestore.WriteMonthlyPeriods) {
		t.Error("engine config did not receive write_monthly_periods=true")
	}

	// A pre-existing job (nil Tracestore, never normalized) must stay nil so the
	// engine skips writes — backward compatibility for old runs.
	old := &CreateJobRequest{RunName: "old"}
	if toEngineConfig(old).Tracestore != nil {
		t.Error("un-normalized request should leave engine Tracestore nil (no retroactive writes)")
	}
}
