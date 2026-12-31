package auditworkbook

// solve.go — workbook-solve-for T-130: the generic Layer-2 re-solver. A
// SolveSpec names a changing input (workbook defined name) and a residual
// cell; Solve bisects the changing value over excelize's calc engine until
// the bracket converges, then snaps to the penny the way the engine's
// solve_to_maturity solver does (smallest value whose residual is ≥ 0).
//
// The spec is deliberately residual-agnostic: the follow-on CRVM/VM-21
// validation workbooks reuse it unchanged against their own residual cells.
//
// Convergence is on the BRACKET WIDTH of the changing value, not on the
// residual magnitude: a solve residual can be discontinuous at the boundary
// (the endowment residual jumps from −SpecifiedAmount to positive when the projection
// stops lapsing), so no residual-tolerance criterion is attainable in
// general. The engine converges the same way (hi − lo ≤ half-penny, then
// snap-to-penny + re-verify).

import (
	"fmt"
	"math"
	"strconv"
	"strings"

	"github.com/xuri/excelize/v2"
)

// SolveSpec configures one bisection re-solve on a workbook.
type SolveSpec struct {
	// Name labels the solve in errors and provenance (e.g. "endowment_premium").
	Name string
	// ChangingName is the workbook defined name of the input to drive
	// (e.g. "SolvePremium"). Must resolve to a single cell.
	ChangingName string
	// ResidualCell is the sheet-qualified residual cell ("Solve!B12"), or a
	// workbook defined name ("ResidualCell"). The residual convention is the
	// engine's: negative = underfunded, ≥ 0 = condition met; the solve finds
	// the smallest changing value with residual ≥ 0.
	ResidualCell string
	// Lo, Hi bracket the answer: residual(Lo) < 0 ≤ residual(Hi) is required
	// (bracket refusal otherwise, naming both endpoints).
	Lo, Hi float64
	// Tolerance is the bracket-width convergence criterion on the changing
	// value (the engine uses 0.005 — half a penny — then snaps).
	Tolerance float64
	// MaxIterations caps the bisection (loud error when exceeded — NFR-103).
	MaxIterations int
	// NoSnap skips the snap-to-penny and returns the ENDOWING bracket
	// endpoint at full f64 instead — the engine's GMP convention
	// (ul-model-reg-gmf REQ-302 / the gmp-full-precision-required ruling:
	// a valuation-grade GMP is never rounded). The bisection additionally
	// stops when the midpoint stops moving (bracket exhausted at f64
	// resolution), so sub-penny tolerances are safe.
	NoSnap bool
}

// SolveResult is the converged outcome, written into the sheet by the gate.
type SolveResult struct {
	Value         float64
	Iterations    int     // residual evaluations performed
	FinalResidual float64 // residual at Value (in-process calc)
	Method        string  // "bisection"
}

// Provenance renders the locked provenance string the gate writes next to
// the resolved value.
func (r SolveResult) Provenance() string {
	return fmt.Sprintf("%s / %d evaluations / final residual %.4f", r.Method, r.Iterations, r.FinalResidual)
}

// definedNameCell resolves a workbook defined name to (sheet, cell).
func definedNameCell(f *excelize.File, name string) (string, string, error) {
	for _, dn := range f.GetDefinedName() {
		if dn.Name != name {
			continue
		}
		sheet, cell, err := splitCellRef(dn.RefersTo)
		if err != nil {
			return "", "", fmt.Errorf("defined name %s: %w", name, err)
		}
		return sheet, cell, nil
	}
	return "", "", fmt.Errorf("defined name %q not found in workbook", name)
}

// splitCellRef splits "'Sheet Name'!$B$12" / "Sheet!B12" into (sheet, cell).
func splitCellRef(ref string) (string, string, error) {
	i := strings.LastIndex(ref, "!")
	if i < 0 {
		return "", "", fmt.Errorf("cell reference %q is not sheet-qualified", ref)
	}
	sheet := strings.Trim(ref[:i], "'")
	cell := strings.ReplaceAll(ref[i+1:], "$", "")
	if sheet == "" || cell == "" {
		return "", "", fmt.Errorf("cell reference %q is malformed", ref)
	}
	return sheet, cell, nil
}

// Solve bisects spec.ChangingName over the workbook's live formulas until
// the bracket narrows to spec.Tolerance, then snaps to the penny (smallest
// penny value whose residual is ≥ 0 — the engine's convention). The
// workbook is left with the changing cell at the RESOLVED value; callers
// that ship the artifact reset it afterwards.
func Solve(f *excelize.File, spec SolveSpec) (SolveResult, error) {
	res := SolveResult{Method: "bisection"}
	inSheet, inCell, err := definedNameCell(f, spec.ChangingName)
	if err != nil {
		return res, fmt.Errorf("solve %s: %w", spec.Name, err)
	}
	// The residual may be given as a defined name or a sheet-qualified ref.
	rSheet, rCell, err := definedNameCell(f, spec.ResidualCell)
	if err != nil {
		if rSheet, rCell, err = splitCellRef(spec.ResidualCell); err != nil {
			return res, fmt.Errorf("solve %s: residual %q is neither a defined name nor a sheet-qualified cell", spec.Name, spec.ResidualCell)
		}
	}

	residualAt := func(x float64) (float64, error) {
		if err := f.SetCellFloat(inSheet, inCell, x, -1, 64); err != nil {
			return 0, err
		}
		raw, err := f.CalcCellValue(rSheet, rCell, excelize.Options{RawCellValue: true})
		if err != nil {
			return 0, fmt.Errorf("recalc %s!%s at %s=%.4f: %w", rSheet, rCell, spec.ChangingName, x, err)
		}
		v, err := strconv.ParseFloat(raw, 64)
		if err != nil {
			return 0, fmt.Errorf("residual %s!%s at %s=%.4f is %q, not numeric", rSheet, rCell, spec.ChangingName, x, raw)
		}
		res.Iterations++
		return v, nil
	}

	rLo, err := residualAt(spec.Lo)
	if err != nil {
		return res, fmt.Errorf("solve %s: %w", spec.Name, err)
	}
	rHi, err := residualAt(spec.Hi)
	if err != nil {
		return res, fmt.Errorf("solve %s: %w", spec.Name, err)
	}
	if !(rLo < 0 && rHi >= 0) {
		return res, fmt.Errorf(
			"solve %s: bracket refused — residual(%.4f) = %.4f, residual(%.4f) = %.4f; need residual(Lo) < 0 ≤ residual(Hi)",
			spec.Name, spec.Lo, rLo, spec.Hi, rHi)
	}

	lo, hi := spec.Lo, spec.Hi
	rHiLast := rHi
	for hi-lo > spec.Tolerance {
		if res.Iterations >= spec.MaxIterations {
			return res, fmt.Errorf(
				"solve %s: iteration cap %d exceeded with bracket [%.6f, %.6f] still wider than %.6f — residual may be pathological (NFR-103)",
				spec.Name, spec.MaxIterations, lo, hi, spec.Tolerance)
		}
		mid := (lo + hi) / 2
		if mid <= lo || mid >= hi {
			break // bracket exhausted at f64 resolution
		}
		r, err := residualAt(mid)
		if err != nil {
			return res, fmt.Errorf("solve %s: %w", spec.Name, err)
		}
		if r >= 0 {
			hi = mid
			rHiLast = r
		} else {
			lo = mid
		}
	}

	if spec.NoSnap {
		// GMP convention (REQ-302): the ENDOWING endpoint at raw f64 —
		// no snap, no rounding. rHiLast is the residual last evaluated at
		// the current hi (hi only ever moves to an evaluated point).
		res.Value = hi
		res.FinalResidual = rHiLast
		return res, nil
	}

	// Snap-to-penny + re-verify (engine convention): the candidate is the
	// midpoint rounded to the penny; if the snap rounded below the boundary,
	// bump one cent.
	candidate := math.Round((lo+hi)/2*100) / 100
	r, err := residualAt(candidate)
	if err != nil {
		return res, fmt.Errorf("solve %s: %w", spec.Name, err)
	}
	if r < 0 {
		candidate += 0.01
		if r, err = residualAt(candidate); err != nil {
			return res, fmt.Errorf("solve %s: %w", spec.Name, err)
		}
		if r < 0 {
			return res, fmt.Errorf(
				"solve %s: snapped value %.2f still fails (residual %.4f) — bracket converged on a non-boundary point",
				spec.Name, candidate, r)
		}
	}
	res.Value = candidate
	res.FinalResidual = r
	return res, nil
}
