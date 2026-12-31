package auditworkbook

// Unit tests for the workbook builder (T-020/T-021/T-022/T-023/T-025
// structure checks). These use the real golden config from the repo data
// files plus fabricated period data — engine-true values are exercised by
// the ClickHouse-gated integration test.

import (
	"bytes"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/xuri/excelize/v2"
)

func fabricatedInputs(t *testing.T) (*WorkbookConfig, []PeriodRow, TraceFields, Provenance) {
	t.Helper()
	cfg := loadGolden(t)
	periods := make([]PeriodRow, cfg.ProjectionMonths)
	traces := TraceFields{
		"net_amount_at_risk": make(map[uint32]float64, cfg.ProjectionMonths),
		"surrender_charge":   make(map[uint32]float64, cfg.ProjectionMonths),
	}
	for m := 1; m <= cfg.ProjectionMonths; m++ {
		periods[m-1] = PeriodRow{
			Month: uint32(m), BomInforce: 1, EomInforce: 1,
			Premium: 300, DeathBenefit: cfg.SpecifiedAmount,
		}
		traces["net_amount_at_risk"][uint32(m)] = 100_000
		traces["surrender_charge"][uint32(m)] = 10
	}
	prov := Provenance{
		RunID:     uuid.MustParse("f79074cc-dcad-4a11-872a-65b42e96a10a"),
		PolicyID:  "1",
		Commit:    "deadbeef",
		Generated: time.Date(2026, 7, 11, 0, 0, 0, 0, time.UTC),
	}
	return cfg, periods, traces, prov
}

func buildTestWorkbook(t *testing.T) *excelize.File {
	t.Helper()
	cfg, periods, traces, prov := fabricatedInputs(t)
	f, err := BuildWorkbook(MVPRegistry(), cfg, periods, traces, prov)
	if err != nil {
		t.Fatalf("BuildWorkbook: %v", err)
	}
	return f
}

// buildTestSolveWorkbook builds the 6-sheet solve variant (workbook-solve-for).
func buildTestSolveWorkbook(t *testing.T) *excelize.File {
	t.Helper()
	cfg, periods, traces, prov := fabricatedInputs(t)
	cfg.Solve = &SolveInputs{SolvedPremium: 3728.33}
	f, err := BuildWorkbook(MVPRegistry(), cfg, periods, traces, prov)
	if err != nil {
		t.Fatalf("BuildWorkbook (solve): %v", err)
	}
	return f
}

func TestWorkbookSheetOrder(t *testing.T) {
	f := buildTestWorkbook(t)
	got := f.GetSheetList()
	want := []string{SheetReadme, SheetAssumptions, SheetProjection, SheetTieOut}
	if len(got) != len(want) {
		t.Fatalf("sheets = %v, want %v", got, want)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("sheet %d = %q, want %q (order matters: README first)", i, got[i], want[i])
		}
	}
}

func TestWorkbookDefinedNames(t *testing.T) {
	f := buildTestWorkbook(t)
	names := make(map[string]string)
	for _, dn := range f.GetDefinedName() {
		names[dn.Name] = dn.RefersTo
	}
	for _, want := range []string{
		"SpecifiedAmount", "IssueAge", "AnnualPremium", "PremiumMode", "InitialAV",
		"PremiumLoadPct", "PolicyFee", "CreditedRate", "GuarRate", "Tolerance",
		"COI_Table", "GPT_Table", "UnitLoad_Sched", "TieOutGate",
	} {
		ref, ok := names[want]
		if !ok {
			t.Errorf("defined name %q missing", want)
			continue
		}
		if !strings.Contains(ref, "!") {
			t.Errorf("defined name %q refers to %q — not sheet-qualified", want, ref)
		}
	}
}

// T-021 verify: spot-check formula text at the specified cells; formula
// columns hold no raw values.
func TestProjectionFormulaSpotChecks(t *testing.T) {
	f := buildTestWorkbook(t)
	order, err := MVPRegistry().TopoOrder()
	if err != nil {
		t.Fatal(err)
	}
	cols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cols[qid] = letter
	}
	cell := func(qid string, month int) string {
		return cols[qid] + strconv.Itoa(projDataStart+month-1)
	}

	checks := []struct {
		qid      string
		month    int
		contains []string
	}{
		{"beg_av", 1, []string{"InitialAV"}},
		{"beg_av", 2, []string{cell("eom_av", 1)}}, // {prev:eom_av} recurrence
		{"eom_av", 1, []string{cell("av_after_pe", 1), cell("coi", 1), cell("interest", 1)}},
		{"nar", 13, []string{"MAX(", cell("disc_db", 13), cell("av_after_pe", 13)}},
		{"coi", 24, []string{cell("nar", 24), cell("coi_rate_m", 24)}},
		{"death_benefit", 120, []string{"MAX(SpecifiedAmount,", cell("gpt_pct", 120), cell("av_after_pe", 120)}},
		{"premium", 7, []string{"AnnualPremium/PremiumMode"}},
	}
	for _, c := range checks {
		addr := cell(c.qid, c.month)
		formula, err := f.GetCellFormula(SheetProjection, addr)
		if err != nil {
			t.Fatalf("%s month %d (%s): %v", c.qid, c.month, addr, err)
		}
		if formula == "" {
			t.Errorf("%s month %d (%s): no formula — raw value in a formula column?", c.qid, c.month, addr)
			continue
		}
		for _, want := range c.contains {
			if !strings.Contains(formula, want) {
				t.Errorf("%s month %d formula %q does not contain %q", c.qid, c.month, formula, want)
			}
		}
	}

	// The month index is the one literal column.
	v, err := f.GetCellValue(SheetProjection, cell("mo", 240))
	if err != nil || v != "240" {
		t.Errorf("mo month 240 = %q (err %v), want literal 240", v, err)
	}
	if formula, _ := f.GetCellFormula(SheetProjection, cell("mo", 240)); formula != "" {
		t.Errorf("mo column must be literal, got formula %q", formula)
	}
}

// T-025 verify: custom document properties survive a save/reopen round-trip,
// and there is no path to a workbook without CaptureCalculationTrace=true —
// BuildWorkbook refuses inputs with missing NAR months.
func TestProvenanceStampRoundTrip(t *testing.T) {
	f := buildTestWorkbook(t)
	var buf bytes.Buffer
	if err := f.Write(&buf); err != nil {
		t.Fatal(err)
	}
	reopened, err := excelize.OpenReader(&buf)
	if err != nil {
		t.Fatal(err)
	}
	props, err := reopened.GetCustomProps()
	if err != nil {
		t.Fatal(err)
	}
	byName := map[string]any{}
	for _, p := range props {
		byName[p.Name] = p.Value
	}
	if v, ok := byName["RIPS.CaptureCalculationTrace"]; !ok || v != true {
		t.Errorf("RIPS.CaptureCalculationTrace = %v (present %v), want true", v, ok)
	}
	if v := byName["RIPS.RunID"]; v != "f79074cc-dcad-4a11-872a-65b42e96a10a" {
		t.Errorf("RIPS.RunID = %v", v)
	}
	if v := byName["RIPS.PolicyID"]; v != "1" {
		t.Errorf("RIPS.PolicyID = %v", v)
	}
	if v := byName["RIPS.Commit"]; v != "deadbeef" {
		t.Errorf("RIPS.Commit = %v", v)
	}
}

func TestBuildRefusesIncompleteTrace(t *testing.T) {
	cfg, periods, traces, prov := fabricatedInputs(t)
	delete(traces["net_amount_at_risk"], 120)
	_, err := BuildWorkbook(MVPRegistry(), cfg, periods, traces, prov)
	if err == nil {
		t.Fatal("BuildWorkbook accepted a NAR map with a missing month")
	}
	if !strings.Contains(err.Error(), "trace capture incomplete") {
		t.Errorf("error %q does not name the trace-capture gap", err)
	}
	// The surrender-charge trace is load-bearing too (workbook-solve-for).
	cfg2, periods2, traces2, prov2 := fabricatedInputs(t)
	delete(traces2["surrender_charge"], 7)
	if _, err := BuildWorkbook(MVPRegistry(), cfg2, periods2, traces2, prov2); err == nil {
		t.Fatal("BuildWorkbook accepted a surrender_charge map with a missing month")
	}
}

// T-022 verify: README is first, locked, and carries the faithfulness
// statement and the trace-capture line verbatim.
func TestReadmeContent(t *testing.T) {
	f := buildTestWorkbook(t)
	rows, err := f.GetRows(SheetReadme)
	if err != nil {
		t.Fatal(err)
	}
	all := ""
	for _, r := range rows {
		for _, c := range r {
			all += c + "\n"
		}
	}
	for _, want := range []string{
		"one notch weaker than an engine-declared manifest",
		"Calculation trace captured: YES",
		"deadbeef",
		"f79074cc-dcad-4a11-872a-65b42e96a10a",
	} {
		if !strings.Contains(all, want) {
			t.Errorf("README missing %q", want)
		}
	}
}
