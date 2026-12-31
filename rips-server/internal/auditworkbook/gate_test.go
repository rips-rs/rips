package auditworkbook

// Unit tests for the gate's pure pieces (T-031 diff, T-033 sampling) — no
// LibreOffice, no ClickHouse. The end-to-end gate (headless recalc, error
// scan, deliberate-sabotage detection) runs in the integration suite.

import (
	"strings"
	"testing"
)

func gateFixture(t *testing.T) (*Registry, []PeriodRow, TraceFields, map[string]map[int]float64) {
	t.Helper()
	reg := MVPRegistry()
	const n = 24
	periods := make([]PeriodRow, n)
	traces := TraceFields{
		"net_amount_at_risk": make(map[uint32]float64, n),
		"surrender_charge":   make(map[uint32]float64, n),
	}
	formulaVals := map[string]map[int]float64{}
	order, err := reg.TopoOrder()
	if err != nil {
		t.Fatal(err)
	}
	for m := 1; m <= n; m++ {
		periods[m-1] = PeriodRow{
			Month: uint32(m), BomInforce: 1, EomInforce: 1,
			BomAccountValue: float64(100 * m), Premium: 300, CoiCharge: 8,
			ExpenseCharges: 100, InterestCredited: 2, DeathBenefit: 250000,
			EomAccountValue: float64(100*m + 100),
			SurrenderValue:  float64(100*m + 90),
		}
		traces["net_amount_at_risk"][uint32(m)] = 249000
		traces["surrender_charge"][uint32(m)] = 10
	}
	for _, qid := range order {
		e := reg.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		a, _ := AlignmentFor(qid)
		formulaVals[qid] = map[int]float64{}
		for m := 1; m <= n; m++ {
			v, err := perContractValue(a, periods[m-1], traces)
			if err != nil {
				t.Fatal(err)
			}
			formulaVals[qid][m] = v // exact match: zero failures by construction
		}
	}
	return reg, periods, traces, formulaVals
}

func allMonths(n int) []int {
	out := make([]int, n)
	for i := range out {
		out[i] = i + 1
	}
	return out
}

func TestDiffPassesOnExactMatch(t *testing.T) {
	reg, periods, traces, formulaVals := gateFixture(t)
	failures, err := DiffFormulaValues(reg, formulaVals, periods, traces, allMonths(24))
	if err != nil {
		t.Fatal(err)
	}
	if len(failures) != 0 {
		t.Fatalf("expected zero failures, got %v", failures)
	}
}

// T-031 verify: a wrong value produces a failure naming the QID and the first
// failing period; values inside tolerance do not.
func TestDiffNamesQuantityAndFirstFailingPeriod(t *testing.T) {
	reg, periods, traces, formulaVals := gateFixture(t)
	formulaVals["eom_av"][7] += 0.005  // inside the $0.01 tolerance — no failure
	formulaVals["eom_av"][13] += 25.0  // first genuine miss
	formulaVals["eom_av"][20] -= 100.0 // later miss
	failures, err := DiffFormulaValues(reg, formulaVals, periods, traces, allMonths(24))
	if err != nil {
		t.Fatal(err)
	}
	if len(failures) != 2 {
		t.Fatalf("expected 2 failures, got %d: %v", len(failures), failures)
	}
	if failures[0].QID != "eom_av" || failures[0].Month != 13 {
		t.Errorf("first failure = %s month %d, want eom_av month 13", failures[0].QID, failures[0].Month)
	}
	report := &GateReport{Failures: failures, Months: allMonths(24)}
	if report.Pass() {
		t.Error("report with failures must not pass")
	}
	if s := report.String(); !strings.Contains(s, "eom_av") || !strings.Contains(s, "month 13") {
		t.Errorf("report %q does not name eom_av month 13", s)
	}
}

func TestDiffErrorsOnMissingRecalcValue(t *testing.T) {
	reg, periods, traces, formulaVals := gateFixture(t)
	delete(formulaVals["coi"], 5)
	_, err := DiffFormulaValues(reg, formulaVals, periods, traces, allMonths(24))
	if err == nil || !strings.Contains(err.Error(), "coi") {
		t.Fatalf("want an error naming coi month 5, got %v", err)
	}
}

// T-032 verify (wiring): a registry entry with a nonexistent engine QID
// surfaces as a coverage failure through the report.
func TestCoverageGapFailsGateReport(t *testing.T) {
	_, _, traces, _ := gateFixture(t)
	mp, trace := emittedColumns(traces)
	delete(mp, "eom_account_value") // simulate the engine no longer emitting it
	missing := MVPRegistry().MissingEngineColumns(mp, trace)
	report := &GateReport{MissingCols: missing}
	if report.Pass() {
		t.Fatal("coverage gap must fail the gate")
	}
	if s := report.String(); !strings.Contains(s, "eom_account_value") {
		t.Errorf("report %q does not name the missing column", s)
	}
}

func TestEmittedTraceRequiresNAR(t *testing.T) {
	_, trace := emittedColumns(nil)
	if trace["net_amount_at_risk"] {
		t.Error("empty NAR map must not claim the trace column is emitted")
	}
}

// T-033 verify: the sampled subset has the spec shape (~25 periods on 240).
func TestSampledMonths(t *testing.T) {
	got := SampledMonths(240)
	if len(got) < 20 || len(got) > 30 {
		t.Errorf("sampled 240 → %d periods, want ~25: %v", len(got), got)
	}
	must := map[int]bool{1: true, 2: true, 12: true, 24: true, 240: true, 239: true}
	for _, m := range got {
		delete(must, m)
	}
	if len(must) != 0 {
		t.Errorf("sampled set missing required months %v", must)
	}
	for i := 1; i < len(got); i++ {
		if got[i] <= got[i-1] {
			t.Errorf("sampled months not strictly increasing: %v", got)
		}
	}
	if short := SampledMonths(2); len(short) != 2 || short[0] != 1 || short[1] != 2 {
		t.Errorf("SampledMonths(2) = %v, want [1 2]", short)
	}
}
