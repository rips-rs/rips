package auditworkbook

// sheet_tieout.go — T-023: one row per (tie-out quantity, month). The engine's
// per-contract value sits as blue data next to a green cross-sheet link into
// the Projection sheet; |Δ| and a PASS/FAIL cell (against the Tolerance named
// input) complete the row, with a summary gate cell at the foot. The
// per-contract recovery follows the alignment basis classification
// (alignment.go): pool columns divide by the period's BOM/EOM inforce.

import (
	"fmt"

	"github.com/xuri/excelize/v2"
)

const tieDataStart = 2 // row 1 is the header

func buildTieOutSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig, periods []PeriodRow, traces TraceFields, cols map[string]string) error {
	sheet := SheetTieOut

	headers := []string{"Quantity", "Month", "Engine (per-contract)", "Workbook formula", "|Δ|", "Result"}
	for i, h := range headers {
		col, err := excelize.ColumnNumberToName(i + 1)
		if err != nil {
			return err
		}
		if err := f.SetCellStr(sheet, col+"1", h); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, col+"1", col+"1", st.tableHeader); err != nil {
			return err
		}
	}

	engineStyle, err := f.NewStyle(&excelize.Style{
		Font:         &excelize.Font{Color: "0000CC"},
		Protection:   &excelize.Protection{Locked: false},
		CustomNumFmt: ptr("#,##0.0000"),
	})
	if err != nil {
		return err
	}
	linkStyle, err := f.NewStyle(&excelize.Style{
		Font:         &excelize.Font{Color: "006100"},
		Protection:   &excelize.Protection{Locked: true},
		CustomNumFmt: ptr("#,##0.0000"),
	})
	if err != nil {
		return err
	}
	diffStyle, err := f.NewStyle(&excelize.Style{
		Protection:   &excelize.Protection{Locked: true},
		CustomNumFmt: ptr("0.000000"),
	})
	if err != nil {
		return err
	}

	order, err := reg.TopoOrder()
	if err != nil {
		return err
	}

	row := tieDataStart
	for _, qid := range order {
		e := reg.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		a, ok := AlignmentFor(qid)
		if !ok {
			return fmt.Errorf("tie-out quantity %q has no alignment", qid)
		}
		for m := 1; m <= cfg.ProjectionMonths; m++ {
			engineVal, err := perContractValue(a, periods[m-1], traces)
			if err != nil {
				return fmt.Errorf("%s month %d: %w", qid, m, err)
			}
			if err := f.SetCellStr(sheet, fmt.Sprintf("A%d", row), qid); err != nil {
				return err
			}
			if err := f.SetCellInt(sheet, fmt.Sprintf("B%d", row), int64(m)); err != nil {
				return err
			}
			cEng := fmt.Sprintf("C%d", row)
			if err := f.SetCellFloat(sheet, cEng, engineVal, -1, 64); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cEng, cEng, engineStyle); err != nil {
				return err
			}
			cLink := fmt.Sprintf("D%d", row)
			if err := f.SetCellFormula(sheet, cLink,
				fmt.Sprintf("=%s!%s", SheetProjection, projCell(cols, qid, m))); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cLink, cLink, linkStyle); err != nil {
				return err
			}
			cDiff := fmt.Sprintf("E%d", row)
			if err := f.SetCellFormula(sheet, cDiff, fmt.Sprintf("=ABS(C%d-D%d)", row, row)); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cDiff, cDiff, diffStyle); err != nil {
				return err
			}
			tol := "Tolerance"
			if e.Tolerance != nil {
				tol = fmt.Sprintf("%g", *e.Tolerance)
			}
			cRes := fmt.Sprintf("F%d", row)
			if err := f.SetCellFormula(sheet, cRes,
				fmt.Sprintf(`=IF(E%d<=%s,"PASS","FAIL")`, row, tol)); err != nil {
				return err
			}
			row++
		}
	}
	lastData := row - 1

	// Conditional formatting on the Result column: green PASS / red FAIL.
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
	area := fmt.Sprintf("F%d:F%d", tieDataStart, lastData)
	if err := f.SetConditionalFormat(sheet, area, []excelize.ConditionalFormatOptions{
		{Type: "cell", Criteria: "equal to", Value: `"FAIL"`, Format: &failFmt},
		{Type: "cell", Criteria: "equal to", Value: `"PASS"`, Format: &passFmt},
	}); err != nil {
		return err
	}

	// Summary gate at the foot (named for the README and the PR-4 gate).
	gateLabel := fmt.Sprintf("A%d", lastData+2)
	gateCell := fmt.Sprintf("F%d", lastData+2)
	if err := f.SetCellStr(sheet, gateLabel, "TIE-OUT GATE (all rows)"); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, gateLabel, gateLabel, st.tableHeader); err != nil {
		return err
	}
	if err := f.SetCellFormula(sheet, gateCell,
		fmt.Sprintf(`=IF(COUNTIF(F%d:F%d,"FAIL")=0,"PASS","FAIL")`, tieDataStart, lastData)); err != nil {
		return err
	}
	if err := f.SetConditionalFormat(sheet, gateCell+":"+gateCell, []excelize.ConditionalFormatOptions{
		{Type: "cell", Criteria: "equal to", Value: `"FAIL"`, Format: &failFmt},
		{Type: "cell", Criteria: "equal to", Value: `"PASS"`, Format: &passFmt},
	}); err != nil {
		return err
	}
	if err := f.SetDefinedName(&excelize.DefinedName{
		Name:     "TieOutGate",
		RefersTo: fmt.Sprintf("'%s'!$%s", sheet, gateCell),
	}); err != nil {
		return err
	}

	for _, w := range []struct {
		col   string
		width float64
	}{{"A", 16}, {"B", 8}, {"C", 18}, {"D", 18}, {"E", 12}, {"F", 9}} {
		if err := f.SetColWidth(sheet, w.col, w.col, w.width); err != nil {
			return err
		}
	}
	if err := f.SetPanes(sheet, &excelize.Panes{
		Freeze:      true,
		YSplit:      1,
		TopLeftCell: fmt.Sprintf("A%d", tieDataStart),
		ActivePane:  "bottomLeft",
	}); err != nil {
		return err
	}
	return protectSignalOnly(f, sheet)
}

// perContractValue recovers the per-contract engine value for one alignment
// from the flat period row (or the trace field maps), per the ContractBasis
// classification.
func perContractValue(a Alignment, p PeriodRow, traces TraceFields) (float64, error) {
	if a.Source == SourceTrace {
		vals, ok := traces[a.Column]
		if !ok {
			return 0, fmt.Errorf("no trace values for engine column %q", a.Column)
		}
		return vals[p.Month], nil
	}
	var pool float64
	switch a.Column {
	case "bom_account_value":
		pool = p.BomAccountValue
	case "premium":
		pool = p.Premium
	case "expense_charges":
		pool = p.ExpenseCharges
	case "coi_charge":
		pool = p.CoiCharge
	case "interest_credited":
		pool = p.InterestCredited
	case "eom_account_value":
		pool = p.EomAccountValue
	case "death_benefit":
		pool = p.DeathBenefit
	case "surrender_value":
		pool = p.SurrenderValue
	case "maturity_benefit":
		pool = p.MaturityBenefit
	default:
		return 0, fmt.Errorf("no PeriodRow field for engine column %q", a.Column)
	}
	switch a.Basis {
	case BasisPerContract:
		return pool, nil
	case BasisPoolBOMInforce:
		if p.BomInforce <= 0 {
			return 0, fmt.Errorf("bom_inforce is %v; cannot recover per-contract value", p.BomInforce)
		}
		return pool / p.BomInforce, nil
	case BasisPoolEOMInforce:
		if p.EomInforce <= 0 {
			return 0, fmt.Errorf("eom_inforce is %v; cannot recover per-contract value", p.EomInforce)
		}
		return pool / p.EomInforce, nil
	default:
		return 0, fmt.Errorf("unknown contract basis %q", a.Basis)
	}
}

func ptr[T any](v T) *T { return &v }
