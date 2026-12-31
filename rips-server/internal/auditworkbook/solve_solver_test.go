package auditworkbook

// solve_solver_test.go — T-130 unit tests: exact convergence on a synthetic
// affine residual, bracket refusal naming the endpoints, and the loud
// iteration-cap error (NFR-103). No LibreOffice, no ClickHouse.

import (
	"strings"
	"testing"

	"github.com/xuri/excelize/v2"
)

// affineWorkbook builds a minimal workbook whose residual is 2·X − 1000:
// the smallest X with residual ≥ 0 is exactly 500.
func affineWorkbook(t *testing.T) *excelize.File {
	t.Helper()
	f := excelize.NewFile()
	if err := f.SetCellFloat("Sheet1", "B1", 0, -1, 64); err != nil {
		t.Fatal(err)
	}
	if err := f.SetDefinedName(&excelize.DefinedName{Name: "X", RefersTo: "Sheet1!$B$1"}); err != nil {
		t.Fatal(err)
	}
	if err := f.SetCellFormula("Sheet1", "B2", "=2*X-1000"); err != nil {
		t.Fatal(err)
	}
	if err := f.SetDefinedName(&excelize.DefinedName{Name: "TestResidual", RefersTo: "Sheet1!$B$2"}); err != nil {
		t.Fatal(err)
	}
	return f
}

func TestSolveConvergesExactlyOnAffineResidual(t *testing.T) {
	f := affineWorkbook(t)
	res, err := Solve(f, SolveSpec{
		Name: "affine", ChangingName: "X", ResidualCell: "TestResidual",
		Lo: 0, Hi: 1000, Tolerance: 0.005, MaxIterations: 60,
	})
	if err != nil {
		t.Fatalf("Solve: %v", err)
	}
	if res.Value != 500.00 {
		t.Errorf("Value = %v, want exactly 500.00 (penny-snapped root)", res.Value)
	}
	if res.FinalResidual < 0 {
		t.Errorf("FinalResidual = %v, want >= 0", res.FinalResidual)
	}
	if res.Iterations == 0 || res.Method != "bisection" {
		t.Errorf("result provenance incomplete: %+v", res)
	}
	if p := res.Provenance(); !strings.Contains(p, "bisection") || !strings.Contains(p, "residual") {
		t.Errorf("Provenance() = %q", p)
	}
}

// The residual cell may also be given sheet-qualified rather than as a
// defined name.
func TestSolveAcceptsSheetQualifiedResidual(t *testing.T) {
	f := affineWorkbook(t)
	res, err := Solve(f, SolveSpec{
		Name: "affine", ChangingName: "X", ResidualCell: "Sheet1!B2",
		Lo: 0, Hi: 1000, Tolerance: 0.005, MaxIterations: 60,
	})
	if err != nil {
		t.Fatalf("Solve: %v", err)
	}
	if res.Value != 500.00 {
		t.Errorf("Value = %v, want 500.00", res.Value)
	}
}

func TestSolveRefusesBadBracketNamingEndpoints(t *testing.T) {
	f := affineWorkbook(t)
	_, err := Solve(f, SolveSpec{
		Name: "affine", ChangingName: "X", ResidualCell: "TestResidual",
		Lo: 600, Hi: 1000, Tolerance: 0.005, MaxIterations: 60,
	})
	if err == nil {
		t.Fatal("Solve accepted a non-straddling bracket")
	}
	for _, want := range []string{"bracket refused", "600.0000", "1000.0000"} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("bracket error %q does not name %q", err, want)
		}
	}
}

func TestSolveIterationCapIsLoud(t *testing.T) {
	f := affineWorkbook(t)
	_, err := Solve(f, SolveSpec{
		Name: "affine", ChangingName: "X", ResidualCell: "TestResidual",
		Lo: 0, Hi: 1000, Tolerance: 0.000001, MaxIterations: 5,
	})
	if err == nil {
		t.Fatal("Solve did not error at the iteration cap")
	}
	for _, want := range []string{"iteration cap 5", "NFR-103"} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("cap error %q does not mention %q", err, want)
		}
	}
}

func TestSolveUnknownDefinedNameErrors(t *testing.T) {
	f := affineWorkbook(t)
	_, err := Solve(f, SolveSpec{
		Name: "affine", ChangingName: "NoSuchName", ResidualCell: "TestResidual",
		Lo: 0, Hi: 1000, Tolerance: 0.005, MaxIterations: 60,
	})
	if err == nil || !strings.Contains(err.Error(), "NoSuchName") {
		t.Fatalf("want an error naming the missing defined name, got %v", err)
	}
}
