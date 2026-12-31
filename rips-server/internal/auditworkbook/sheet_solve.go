package auditworkbook

// sheet_solve.go — workbook-solve-for T-122: the Solve sheet (5th, after
// Tie-Out). Layer 1 verification surface: the engine's solved endowment
// premium as a blue input, the live residual CSV(T) − DB(T) evaluated on the
// Solve-Projection sheet's cells, the residual verdict against ResidualTol
// (DEC-105), the minimality input the gate fills from its second recalc
// pass, the Go re-solve inputs (written by the PR-3 solver), and the
// in-sheet closed-form P* with its bind-guard (design §2.3).
//
// Terminology (REQ-142): "endowment premium" throughout — the marketing
// concept sometimes called by other names is not an actuarial solve and
// never appears in this artifact.

import (
	"fmt"

	"github.com/xuri/excelize/v2"
)

// solveDefinition is the sheet's prose definition of the quantity being
// verified, pinned by unit test.
const solveDefinition = "Definition: the smallest level annual premium for which the cash surrender value equals or exceeds " +
	"the SPECIFIED AMOUNT at the maturity month (the policy endows for the specified amount — DB-targeting is circular under Option B and corridor-degenerate under Option A). Residual = CSV(T) − SpecifiedAmount evaluated on the " +
	"Solve-Projection sheet's live formulas at the SolvePremium input — with the engine's early-lapse rule: a " +
	"projection whose account value goes negative in any month lapses before maturity, and its residual is −SpecifiedAmount. " +
	"The engine solves the same residual by bisection to $0.01 within the §7702 bracket."

const solveSourceRef = "Engine source: actuarial-math/src/flexible/solve_to_maturity.rs::solve_to_maturity_premium @165; " +
	"residual cv_minus_db_at_maturity @388 (surrender_value − death_benefit at the final projected month)."

func buildSolveSheet(f *excelize.File, st *styles, cfg *WorkbookConfig, sp *solveProjCols) error {
	sheet := SheetSolve
	months := cfg.SolveMonths()

	// Sheet-qualified references into the Solve-Projection sheet's row T.
	spRef := func(cols map[string]string, qid string) string {
		return fmt.Sprintf("'%s'!%s", SheetSolveProjection, projCell(cols, qid, months))
	}

	if err := f.SetCellStr(sheet, "A1", "Solve — endowment premium (SolveToMaturity)"); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return err
	}
	for row, text := range map[int]string{3: solveDefinition, 4: solveSourceRef} {
		cell := fmt.Sprintf("A%d", row)
		if err := f.SetCellStr(sheet, cell, text); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, cell, cell, st.label); err != nil {
			return err
		}
	}

	usd := `$#,##0.00`
	lockedUsd, err := f.NewStyle(&excelize.Style{
		Protection:   &excelize.Protection{Locked: true},
		CustomNumFmt: &usd,
	})
	if err != nil {
		return err
	}
	inputUsd, err := f.NewStyle(&excelize.Style{
		Font:         &excelize.Font{Color: "0000CC"},
		Protection:   &excelize.Protection{Locked: false},
		CustomNumFmt: &usd,
	})
	if err != nil {
		return err
	}

	type solveRow struct {
		row     int
		label   string
		formula string // locked live formula, when set
		value   any    // literal, when set (nil + no formula = empty blue input)
		input   bool   // unlocked blue (engine/gate/solver-written values)
		name    string // workbook defined name over the value cell
	}
	// eom_av column ranges for the survival (early-lapse) checks.
	eomRange := func(cols map[string]string) string {
		return fmt.Sprintf("'%s'!%s%d:%s%d", SheetSolveProjection,
			cols["eom_av"], projDataStart, cols["eom_av"], projDataStart+months-1)
	}

	rows := []solveRow{
		{row: 6, label: "Maturity month T (= MaturityAge×12 − IssueAge×12)",
			formula: "=MaturityAge*12-IssueAge*12", name: "SolveMonthT"},
		{row: 7, label: fmt.Sprintf("Run reporting horizon (months, for contrast — the solve runs to T=%d)", months),
			value: cfg.ProjectionMonths},

		{row: 9, label: "Engine solved endowment premium (trace: solved_endowment_premium)",
			value: cfg.Solve.SolvedPremium, input: true, name: "SolvedPremium"},
		{row: 10, label: "Minimum EOM account value over the solve horizon (< 0 ⇒ the projection lapses before maturity)",
			formula: fmt.Sprintf("=MIN(%s)", eomRange(sp.p0)), name: "MinEomAV"},
		{row: 11, label: "Endowment residual at maturity: CSV(T) − SpecifiedAmount (actuary ruling 2026-07-15: the maturity solve endows FOR THE SPECIFIED AMOUNT — targeting the DB is circular under Option B and corridor-degenerate under Option A)",
			formula: fmt.Sprintf("=%s-SpecifiedAmount", spRef(sp.p0, "surrender_value")),
			name:    "ResidualRaw"},
		{row: 12, label: "Residual (engine convention: −SpecifiedAmount on early lapse, else CSV(T) − SpecifiedAmount)",
			formula: "=IF(MinEomAV<0,-SpecifiedAmount,ResidualRaw)", name: "ResidualCell"},
		{row: 13, label: "Residual verdict (PASS: residual ≥ −ResidualTol)",
			formula: `=IF(ResidualCell>=-ResidualTol,"PASS","FAIL")`, name: "SolveVerdict"},
		{row: 14, label: "Residual at SolvePremium − $0.01 (gate fills via second recalc pass; manual: set SolvePremium one cent lower and record ResidualCell here)",
			input: true, name: "ResidualAtPMinus"},
		{row: 15, label: "Minimality verdict (PASS: residual < 0 one cent below the solved premium)",
			formula: `=IF(ISBLANK(ResidualAtPMinus),"PENDING",IF(ResidualAtPMinus<0,"PASS","FAIL"))`},

		{row: 17, label: "Workbook re-solve (Go bisection; written by the gate solver)",
			input: true, name: "ResolvedPremium"},
		{row: 18, label: "Re-solve provenance (method / iterations / final residual)", input: true, name: "ResolveProvenance"},

		{row: 20, label: fmt.Sprintf("Endowment residual at SolvePremium + $%d (twin column set)", twinPremiumStep),
			formula: fmt.Sprintf("=%s-SpecifiedAmount", spRef(sp.p1, "surrender_value")),
			name:    "ResidualTwin"},
		{row: 21, label: "In-sheet closed form P* — the CSV(T) = SpecifiedAmount crossing (secant over the twin sets; self-flags via the bind guard)",
			formula: fmt.Sprintf("=SolvePremium-ResidualRaw*%d/(ResidualTwin-ResidualRaw)", twinPremiumStep),
			name:    "ClosedFormPremium"},
		{row: 22, label: "Bind-guard (MAX-branch flips between the twin sets, summed over all months)",
			formula: fmt.Sprintf("=SUM('%s'!%s%d:%s%d)", SheetSolveProjection,
				sp.guard, projDataStart, sp.guard, projDataStart+months-1),
			name: "BindGuard"},
		{row: 23, label: "Closed-form status",
			formula: `=IF(BindGuard>0,"WARNING: branch flips between the twin sets — P* is approximate; the engine value is authoritative",` +
				`IF(ClosedFormPremium<SolvePremium-1,"survival constraint binds: the engine premium is the no-lapse boundary (min EOM AV reaches 0 first); P* is the unconstrained endowment crossing below it",` +
				`"P* matches the engine premium — the endowment crossing binds and the projection is affine"))`},
	}

	for _, r := range rows {
		labelCell := fmt.Sprintf("A%d", r.row)
		if err := f.SetCellStr(sheet, labelCell, r.label); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, labelCell, labelCell, st.label); err != nil {
			return err
		}
		cell := fmt.Sprintf("B%d", r.row)
		switch {
		case r.formula != "":
			if err := f.SetCellFormula(sheet, cell, r.formula); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cell, cell, lockedUsd); err != nil {
				return err
			}
		case r.value != nil:
			if err := f.SetCellValue(sheet, cell, r.value); err != nil {
				return err
			}
			style := lockedUsd
			if r.input {
				style = inputUsd
			}
			if err := f.SetCellStyle(sheet, cell, cell, style); err != nil {
				return err
			}
		default:
			// Empty blue input (gate/solver-written).
			if err := f.SetCellStyle(sheet, cell, cell, inputUsd); err != nil {
				return err
			}
		}
		if r.name != "" {
			if err := f.SetDefinedName(&excelize.DefinedName{
				Name:     r.name,
				RefersTo: fmt.Sprintf("'%s'!$B$%d", sheet, r.row),
			}); err != nil {
				return err
			}
		}
	}

	// PASS/FAIL conditional formatting on the two verdict cells.
	passFmt, err := f.NewConditionalStyle(&excelize.Style{
		Font: &excelize.Font{Color: "006100"},
		Fill: excelize.Fill{Type: "pattern", Pattern: 1, Color: []string{"C6EFCE"}},
	})
	if err != nil {
		return err
	}
	failFmt, err := f.NewConditionalStyle(&excelize.Style{
		Font: &excelize.Font{Color: "9C0006"},
		Fill: excelize.Fill{Type: "pattern", Pattern: 1, Color: []string{"FFC7CE"}},
	})
	if err != nil {
		return err
	}
	for _, area := range []string{"B13:B13", "B15:B15"} {
		if err := f.SetConditionalFormat(sheet, area, []excelize.ConditionalFormatOptions{
			{Type: "cell", Criteria: "equal to", Value: `"FAIL"`, Format: &failFmt},
			{Type: "cell", Criteria: "equal to", Value: `"PASS"`, Format: &passFmt},
		}); err != nil {
			return err
		}
	}

	for _, w := range []struct {
		col   string
		width float64
	}{{"A", 95}, {"B", 16}} {
		if err := f.SetColWidth(sheet, w.col, w.col, w.width); err != nil {
			return err
		}
	}
	return protectSignalOnly(f, sheet)
}
