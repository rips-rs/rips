package web

// trace_policy_signals_test.go — unit tests for the solved-premium and
// cap-binding aggregation helpers on traceData.
//
// Tests cover:
//   - extractSolvedPremium: reads field "solved_premium" from any month of
//     a TraceBundle; returns nil when absent.
//   - extractCapBindingStats: counts months where lapse_prevention_gap >
//     lapse_prevention_top_up + ε, computes max shortfall.
//   - Template render coverage for the four combinations:
//     (solved only) / (cap-binding only) / (both) / (neither).
//
// These functions are implemented in pages.go alongside the other trace
// helpers. Tests compile-fail until the implementation exists — this is
// the intended TDD ordering.

import (
	"io"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

// ── Helper builders ─────────────────────────────────────────────────────────

// makeRecord builds a minimal CalculationRecord for the given policy/month/field/value.
func makeRecord(pid string, month uint32, field string, value float64) catalog.CalculationRecord {
	return catalog.CalculationRecord{
		PolicyID: pid,
		Month:    month,
		Field:    field,
		Value:    value,
		Basis:    "Current",
		Phase:    "Output",
	}
}

// makeBundleWithRecords assembles a TraceBundle from a flat record slice,
// building both indexes the same way LoadPolicyTrace does.
func makeBundleWithRecords(pid string, recs []catalog.CalculationRecord) *catalog.TraceBundle {
	byKey := make(map[catalog.TraceKey]int, len(recs))
	byBasisKey := make(map[catalog.BasisTraceKey]int, len(recs))
	for i, r := range recs {
		byBasisKey[catalog.BasisTraceKey{Basis: r.Basis, Month: r.Month, Field: r.Field}] = i
		key := catalog.TraceKey{Month: r.Month, Field: r.Field}
		if _, exists := byKey[key]; !exists || r.Basis == catalog.DefaultBasis {
			byKey[key] = i
		}
	}
	return &catalog.TraceBundle{
		PolicyID:   pid,
		Records:    recs,
		ByKey:      byKey,
		ByBasisKey: byBasisKey,
	}
}

// ── extractSolvedPremium tests ───────────────────────────────────────────────

// TestExtractSolvedPremium_PresentOnAllMonths verifies that when every month
// carries a "solved_premium" record with the same value, extractSolvedPremium
// returns a non-nil pointer to that value.
func TestExtractSolvedPremium_PresentOnAllMonths(t *testing.T) {
	const pid = "P001"
	recs := []catalog.CalculationRecord{
		makeRecord(pid, 1, "solved_premium", 12345.00),
		makeRecord(pid, 2, "solved_premium", 12345.00),
		makeRecord(pid, 3, "solved_premium", 12345.00),
	}
	bundle := makeBundleWithRecords(pid, recs)

	got := extractSolvedPremium(bundle)
	if got == nil {
		t.Fatal("expected non-nil *float64 when solved_premium is present")
	}
	if *got != 12345.00 {
		t.Errorf("extractSolvedPremium = %v, want 12345.00", *got)
	}
}

// TestExtractSolvedPremium_AbsentReturnsNil verifies that when no
// "solved_premium" record exists in the bundle, extractSolvedPremium returns nil.
func TestExtractSolvedPremium_AbsentReturnsNil(t *testing.T) {
	const pid = "P002"
	recs := []catalog.CalculationRecord{
		makeRecord(pid, 1, "premium", 500.00),
		makeRecord(pid, 2, "premium", 500.00),
	}
	bundle := makeBundleWithRecords(pid, recs)

	got := extractSolvedPremium(bundle)
	if got != nil {
		t.Errorf("extractSolvedPremium = %v, want nil when field absent", *got)
	}
}

// TestExtractSolvedPremium_OnlyOnSomeMonths verifies the common engine case:
// "solved_premium" may only appear on certain months. extractSolvedPremium
// should return the first non-zero value found.
func TestExtractSolvedPremium_OnlyOnSomeMonths(t *testing.T) {
	const pid = "P003"
	recs := []catalog.CalculationRecord{
		makeRecord(pid, 1, "premium", 500.00),
		makeRecord(pid, 1, "solved_premium", 9999.50),
		makeRecord(pid, 2, "premium", 500.00),
		// Month 3 has no solved_premium record
	}
	bundle := makeBundleWithRecords(pid, recs)

	got := extractSolvedPremium(bundle)
	if got == nil {
		t.Fatal("expected non-nil *float64 when at least one month has solved_premium")
	}
	if *got != 9999.50 {
		t.Errorf("extractSolvedPremium = %v, want 9999.50", *got)
	}
}

// TestExtractSolvedPremium_NilBundleReturnsNil verifies nil-safety.
func TestExtractSolvedPremium_NilBundleReturnsNil(t *testing.T) {
	if got := extractSolvedPremium(nil); got != nil {
		t.Errorf("extractSolvedPremium(nil) = %v, want nil", *got)
	}
}

// ── extractCapBindingStats tests ─────────────────────────────────────────────

// TestExtractCapBindingStats_NoBindingMonths verifies that when
// lapse_prevention_gap <= lapse_prevention_top_up in every month,
// CapBindingCount == 0 and MaxShortfall == 0.
func TestExtractCapBindingStats_NoBindingMonths(t *testing.T) {
	const pid = "P010"
	recs := []catalog.CalculationRecord{
		makeRecord(pid, 1, "lapse_prevention_top_up", 200.0),
		makeRecord(pid, 1, "lapse_prevention_gap", 200.0),
		makeRecord(pid, 2, "lapse_prevention_top_up", 150.0),
		makeRecord(pid, 2, "lapse_prevention_gap", 100.0), // gap < top_up — not binding
	}
	bundle := makeBundleWithRecords(pid, recs)

	count, maxShortfall := extractCapBindingStats(bundle)
	if count != 0 {
		t.Errorf("CapBindingCount = %d, want 0", count)
	}
	if maxShortfall != 0 {
		t.Errorf("MaxShortfall = %v, want 0", maxShortfall)
	}
}

// TestExtractCapBindingStats_KBindingMonths verifies that when K months have
// lapse_prevention_gap > lapse_prevention_top_up + ε, CapBindingCount == K
// and MaxShortfall == max(gap - top_up) across those months.
func TestExtractCapBindingStats_KBindingMonths(t *testing.T) {
	const pid = "P011"
	// Month 1: gap 300 > top_up 200 → binding, shortfall = 100
	// Month 2: gap 150 <= top_up 150 → not binding
	// Month 3: gap 500 > top_up 200 → binding, shortfall = 300
	recs := []catalog.CalculationRecord{
		makeRecord(pid, 1, "lapse_prevention_top_up", 200.0),
		makeRecord(pid, 1, "lapse_prevention_gap", 300.0),
		makeRecord(pid, 2, "lapse_prevention_top_up", 150.0),
		makeRecord(pid, 2, "lapse_prevention_gap", 150.0),
		makeRecord(pid, 3, "lapse_prevention_top_up", 200.0),
		makeRecord(pid, 3, "lapse_prevention_gap", 500.0),
	}
	bundle := makeBundleWithRecords(pid, recs)

	count, maxShortfall := extractCapBindingStats(bundle)
	if count != 2 {
		t.Errorf("CapBindingCount = %d, want 2", count)
	}
	if maxShortfall != 300.0 {
		t.Errorf("MaxShortfall = %v, want 300.0", maxShortfall)
	}
}

// TestExtractCapBindingStats_TopUpOnlyNoGap verifies that when only
// lapse_prevention_top_up records exist (no gap records), no binding is
// detected — gap defaults to 0 which cannot exceed top_up.
func TestExtractCapBindingStats_TopUpOnlyNoGap(t *testing.T) {
	const pid = "P012"
	recs := []catalog.CalculationRecord{
		makeRecord(pid, 1, "lapse_prevention_top_up", 200.0),
		makeRecord(pid, 2, "lapse_prevention_top_up", 150.0),
	}
	bundle := makeBundleWithRecords(pid, recs)

	count, maxShortfall := extractCapBindingStats(bundle)
	if count != 0 {
		t.Errorf("CapBindingCount = %d, want 0 when no gap records", count)
	}
	if maxShortfall != 0 {
		t.Errorf("MaxShortfall = %v, want 0 when no gap records", maxShortfall)
	}
}

// TestExtractCapBindingStats_NilBundleReturnsZeros verifies nil-safety.
func TestExtractCapBindingStats_NilBundleReturnsZeros(t *testing.T) {
	count, maxShortfall := extractCapBindingStats(nil)
	if count != 0 || maxShortfall != 0 {
		t.Errorf("extractCapBindingStats(nil) = (%d, %v), want (0, 0)", count, maxShortfall)
	}
}

// ── Template render tests ────────────────────────────────────────────────────

// TestTracePolicyTemplateExecutes_NeitherSignal verifies that the trace_policy
// sub-template renders without errors when both SolvedPremium and
// LapsePreventionCapBindingCount are zero/nil (the common case — most policies
// don't use SolveToMaturity or lapse-prevention).
func TestTracePolicyTemplateExecutes_NeitherSignal(t *testing.T) {
	data := traceData{
		View:     "policy",
		RunID:    "run-abc",
		PolicyID: "P001",
		Basis:    "block",
		MonthSummaries: []traceMonthSummary{
			{Month: 1, BomAccountValue: 10000, EomAccountValue: 9800},
		},
	}
	if err := runTraceTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("trace_policy (no signals): %v", err)
	}
}

// TestTracePolicyTemplateExecutes_SolvedPremiumOnly verifies the template
// renders correctly when SolvedPremium is set but no cap-binding occurred.
func TestTracePolicyTemplateExecutes_SolvedPremiumOnly(t *testing.T) {
	sp := 12345.00
	data := traceData{
		View:          "policy",
		RunID:         "run-abc",
		PolicyID:      "P002",
		Basis:         "block",
		SolvedPremium: &sp,
		MonthSummaries: []traceMonthSummary{
			{Month: 1, BomAccountValue: 10000, EomAccountValue: 9800},
		},
	}
	if err := runTraceTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("trace_policy (solved premium): %v", err)
	}
}

// TestTracePolicyTemplateExecutes_CapBindingOnly verifies the template
// renders correctly when cap-binding occurred but no SolveToMaturity ran.
func TestTracePolicyTemplateExecutes_CapBindingOnly(t *testing.T) {
	data := traceData{
		View:                           "policy",
		RunID:                          "run-abc",
		PolicyID:                       "P003",
		Basis:                          "block",
		LapsePreventionCapBindingCount: 3,
		LapsePreventionMaxShortfall:    250.50,
		MonthSummaries: []traceMonthSummary{
			{Month: 1, BomAccountValue: 10000, EomAccountValue: 9800, LapsePreventionTopUp: 200.0},
		},
	}
	if err := runTraceTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("trace_policy (cap binding): %v", err)
	}
}

// TestTracePolicyTemplateExecutes_BothSignals verifies the template renders
// correctly when both SolvedPremium and cap-binding are present.
func TestTracePolicyTemplateExecutes_BothSignals(t *testing.T) {
	sp := 9999.50
	data := traceData{
		View:                           "policy",
		RunID:                          "run-abc",
		PolicyID:                       "P004",
		Basis:                          "block",
		SolvedPremium:                  &sp,
		LapsePreventionCapBindingCount: 1,
		LapsePreventionMaxShortfall:    75.25,
		MonthSummaries: []traceMonthSummary{
			{Month: 1, BomAccountValue: 10000, EomAccountValue: 9800, LapsePreventionTopUp: 820.83},
		},
	}
	if err := runTraceTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("trace_policy (both signals): %v", err)
	}
}
