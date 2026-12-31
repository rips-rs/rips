package catalog

import "testing"

// TestSortedReservesDeterministicOrder pins the template-stability
// contract: SortedReserves returns rows in a fixed alphabetical order
// regardless of map iteration order, so the audit page renders
// identically across renders.
func TestSortedReservesDeterministicOrder(t *testing.T) {
	period := AuditMonthlyPeriod{
		Month: 7,
		Reserves: map[string]AuditReserveBreakdown{
			"tax":           {Nsl: 100},
			"statutory":     {Nsl: 200},
			"best_estimate": {Nsl: 50},
		},
	}
	rows := period.SortedReserves()
	if len(rows) != 3 {
		t.Fatalf("expected 3 rows, got %d", len(rows))
	}
	wantOrder := []string{"best_estimate", "statutory", "tax"}
	for i, want := range wantOrder {
		if rows[i].BasisName != want {
			t.Errorf("rows[%d].BasisName = %q, want %q", i, rows[i].BasisName, want)
		}
	}
}

// TestPolicyHasReserves pins the section-skip contract: if no period
// in the policy carries a reserve breakdown, `HasReserves` is false
// and the audit template skips the entire Reserves section.
func TestPolicyHasReserves(t *testing.T) {
	withReserves := AuditPolicyOutput{
		PolicyID: "P1",
		CurrentRollforward: []AuditMonthlyPeriod{
			{Month: 1},
			{Month: 2, Reserves: map[string]AuditReserveBreakdown{"statutory": {Nsl: 1000}}},
		},
	}
	if !withReserves.HasReserves() {
		t.Errorf("HasReserves should be true when at least one period has reserves")
	}

	withoutReserves := AuditPolicyOutput{
		PolicyID: "P2",
		CurrentRollforward: []AuditMonthlyPeriod{
			{Month: 1},
			{Month: 2},
		},
	}
	if withoutReserves.HasReserves() {
		t.Errorf("HasReserves should be false when no period has reserves")
	}
}

// newBundleFromRecords constructs an indexed TraceBundle from in-memory
// CalculationRecords for unit tests.
func newBundleFromRecords(records []CalculationRecord) *TraceBundle {
	basisIndex := make(map[BasisTraceKey]int, len(records))
	defaultIndex := make(map[TraceKey]int, len(records))
	policyID := ""
	for i, r := range records {
		if policyID == "" {
			policyID = r.PolicyID
		}
		basisIndex[BasisTraceKey{Basis: r.Basis, Month: r.Month, Field: r.Field}] = i
		key := TraceKey{Month: r.Month, Field: r.Field}
		if _, exists := defaultIndex[key]; !exists || r.Basis == DefaultBasis {
			defaultIndex[key] = i
		}
	}
	return &TraceBundle{
		PolicyID:   policyID,
		Records:    records,
		ByKey:      defaultIndex,
		ByBasisKey: basisIndex,
	}
}
