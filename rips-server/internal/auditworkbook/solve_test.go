package auditworkbook

// solve_test.go — workbook-solve-for PR-2 unit tests (T-120/T-121/T-122):
// registry surrender entries, the parameterized Solve-Projection sheet with
// its twin column set and bind-guard, and the Solve sheet's verification
// surface. Engine-true values are exercised by the ClickHouse-gated
// integration test.

import (
	"fmt"
	"strconv"
	"strings"
	"testing"

	"github.com/xuri/excelize/v2"
)

// T-121: the run-horizon Projection sheet must be unchanged by the solve
// work except for the two new registry columns appended AFTER every
// pre-existing column (the topo order of the original quantities is a
// prefix, so existing cell addresses are byte-identical).
func TestProjectionColumnOrderPreservedWithSurrenderAppended(t *testing.T) {
	order, err := MVPRegistry().TopoOrder()
	if err != nil {
		t.Fatal(err)
	}
	idx := map[string]int{}
	for i, qid := range order {
		idx[qid] = i
	}
	for _, qid := range []string{"surrender_charge", "surrender_value"} {
		pos, ok := idx[qid]
		if !ok {
			t.Fatalf("%s missing from topo order", qid)
		}
		if pos < len(order)-2 {
			t.Errorf("%s at position %d, want appended after all %d pre-existing columns (existing cell addresses must not shift)",
				qid, pos, len(order)-2)
		}
	}
}

// T-120: surrender formula spot checks on the run-horizon Projection sheet.
func TestSurrenderFormulaSpotChecks(t *testing.T) {
	f := buildTestWorkbook(t)
	order, _ := MVPRegistry().TopoOrder()
	cols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cols[qid] = letter
	}
	cell := func(qid string, month int) string {
		return cols[qid] + strconv.Itoa(projDataStart+month-1)
	}

	sc, err := f.GetCellFormula(SheetProjection, cell("surrender_charge", 2))
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"VLOOKUP(", "SC_Sched", cell("pol_yr", 2), cell("beg_av", 2)} {
		if !strings.Contains(sc, want) {
			t.Errorf("surrender_charge formula %q missing %q", sc, want)
		}
	}
	sv, err := f.GetCellFormula(SheetProjection, cell("surrender_value", 240))
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"MAX(", cell("eom_av", 240), cell("surrender_charge", 240), "LoanBalance"} {
		if !strings.Contains(sv, want) {
			t.Errorf("surrender_value formula %q missing %q", sv, want)
		}
	}
}

// T-122: sheet order — Solve is 5th (after Tie-Out), Solve-Projection behind
// it; the 4-sheet workbook is untouched when no solve inputs are supplied.
func TestSolveSheetOrder(t *testing.T) {
	f := buildTestSolveWorkbook(t)
	got := f.GetSheetList()
	want := []string{SheetReadme, SheetAssumptions, SheetProjection, SheetTieOut, SheetSolve, SheetSolveProjection}
	if len(got) != len(want) {
		t.Fatalf("sheets = %v, want %v", got, want)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("sheet %d = %q, want %q (Solve must follow Tie-Out)", i, got[i], want[i])
		}
	}
}

// T-121: the Solve-Projection sheet runs to the maturity horizon T with a
// twin column set at SolvePremium+1000 and a bind-guard column.
func TestSolveProjectionShape(t *testing.T) {
	f := buildTestSolveWorkbook(t)
	cfg := loadGolden(t)
	months := (cfg.MaturityAge - cfg.IssueAge) * 12
	order, _ := MVPRegistry().TopoOrder()
	nq := len(order)

	// Primary premium column pays SolvePremium; twin pays (SolvePremium+1000).
	cols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cols[qid] = letter
	}
	p0Prem, err := f.GetCellFormula(SheetSolveProjection, projCell(cols, "premium", 1))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(p0Prem, "SolvePremium/PremiumMode") {
		t.Errorf("P0 premium formula %q must be driven by SolvePremium", p0Prem)
	}
	twinCols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(nq + i + 1)
		twinCols[qid] = letter
	}
	p1Prem, err := f.GetCellFormula(SheetSolveProjection, projCell(twinCols, "premium", 1))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(p1Prem, fmt.Sprintf("(SolvePremium+%d)/PremiumMode", twinPremiumStep)) {
		t.Errorf("P1 premium formula %q must be driven by SolvePremium+%d", p1Prem, twinPremiumStep)
	}

	// T rows: the last data row holds formulas; the row after does not.
	lastCell := projCell(cols, "eom_av", months)
	if formula, _ := f.GetCellFormula(SheetSolveProjection, lastCell); formula == "" {
		t.Errorf("Solve-Projection row T (%s, month %d) has no formula", lastCell, months)
	}
	beyond := projCell(cols, "eom_av", months+1)
	if formula, _ := f.GetCellFormula(SheetSolveProjection, beyond); formula != "" {
		t.Errorf("Solve-Projection has a formula beyond month T at %s: %q", beyond, formula)
	}

	// Bind-guard column: compares the three MAX branches across the twins.
	guardLetter, _ := excelize.ColumnNumberToName(2*nq + 1)
	guard, err := f.GetCellFormula(SheetSolveProjection, guardLetter+strconv.Itoa(projDataStart))
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"IF(AND(", "SpecifiedAmount>=", "LoanBalance>=0"} {
		if !strings.Contains(guard, want) {
			t.Errorf("bind-guard formula %q missing %q", guard, want)
		}
	}
}

// T-122: Solve sheet formulas, defined names, and inputs.
func TestSolveSheetContent(t *testing.T) {
	f := buildTestSolveWorkbook(t)
	cfg := loadGolden(t)
	months := (cfg.MaturityAge - cfg.IssueAge) * 12

	names := map[string]string{}
	for _, dn := range f.GetDefinedName() {
		names[dn.Name] = dn.RefersTo
	}
	for _, want := range []string{
		"SolvePremium", "SolvedPremium", "ResolvedPremium", "ResidualCell",
		"ResidualTol", "ResidualAtPMinus", "ResidualTwin", "ClosedFormPremium", "MinEomAV", "ResidualRaw",
		"BindGuard", "SolveVerdict", "SolveMonthT", "LoanBalance", "MaturityAge",
	} {
		if _, ok := names[want]; !ok {
			t.Errorf("defined name %q missing", want)
		}
	}

	// The engine's solved premium seeds both the reference cell and the
	// SolvePremium what-if input.
	if v, _ := f.GetCellValue(SheetSolve, "B9", excelize.Options{RawCellValue: true}); v != "3728.33" {
		t.Errorf("SolvedPremium cell = %q, want 3728.33", v)
	}

	rawResidual, err := f.GetCellFormula(SheetSolve, "B11")
	if err != nil {
		t.Fatal(err)
	}
	rowT := strconv.Itoa(projDataStart + months - 1)
	if !strings.Contains(rawResidual, SheetSolveProjection) || !strings.Contains(rawResidual, rowT) {
		t.Errorf("raw residual formula %q must reference Solve-Projection row T (%s)", rawResidual, rowT)
	}

	// The effective residual carries the engine's early-lapse rule (a trial
	// whose AV goes negative before maturity has residual -SpecifiedAmount).
	effective, _ := f.GetCellFormula(SheetSolve, "B12")
	if !strings.Contains(effective, "IF(MinEomAV<0,-SpecifiedAmount,ResidualRaw)") {
		t.Errorf("effective residual %q must apply the early-lapse rule", effective)
	}
	minAv, _ := f.GetCellFormula(SheetSolve, "B10")
	if !strings.Contains(minAv, "MIN(") || !strings.Contains(minAv, SheetSolveProjection) {
		t.Errorf("MinEomAV formula %q must MIN over the Solve-Projection eom_av column", minAv)
	}

	verdict, _ := f.GetCellFormula(SheetSolve, "B13")
	if !strings.Contains(verdict, "ResidualCell>=-ResidualTol") {
		t.Errorf("verdict formula %q must test ResidualCell against -ResidualTol (DEC-105)", verdict)
	}

	closed, _ := f.GetCellFormula(SheetSolve, "B21")
	if !strings.Contains(closed, "SolvePremium-ResidualRaw*") || !strings.Contains(closed, "ResidualTwin-ResidualRaw") {
		t.Errorf("closed-form formula %q is not the secant P* on the raw residual", closed)
	}
}

// REQ-141: the README carries the Goal Seek recipe on solve workbooks and
// omits it otherwise. REQ-142: "target premium" never appears in any
// rendered string, on any sheet — the artifact says "endowment premium".
func TestReadmeRecipeAndTerminology(t *testing.T) {
	plain := buildTestWorkbook(t)
	solve := buildTestSolveWorkbook(t)

	allText := func(f *excelize.File) string {
		var sb strings.Builder
		for _, sheet := range f.GetSheetList() {
			rows, err := f.GetRows(sheet)
			if err != nil {
				t.Fatal(err)
			}
			for _, r := range rows {
				for _, c := range r {
					sb.WriteString(c)
					sb.WriteString("\n")
				}
			}
		}
		return sb.String()
	}

	solveText := allText(solve)
	for _, want := range []string{"Goal Seek", "ResidualCell", "SolvePremium", "endowment premium"} {
		if !strings.Contains(solveText, want) {
			t.Errorf("solve workbook missing %q (README recipe / terminology)", want)
		}
	}
	if strings.Contains(allText(plain), "Goal Seek") {
		t.Error("plain workbook must not carry the Goal Seek recipe")
	}
	for name, text := range map[string]string{"plain": allText(plain), "solve": solveText} {
		if strings.Contains(strings.ToLower(text), "target premium") {
			t.Errorf("%s workbook contains the phrase \"target premium\" (REQ-142)", name)
		}
	}
}
