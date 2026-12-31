package auditworkbook

// sheet_vm20.go — workbook-reserve-validation PR-4 (T-231..T-233): the
// VM-20 leg on live formulas.
//
//   NPR (REQ-230): the prescribed-basis prospective from the
//     NPR-Commutation twin (E = 0 — npr.rs @90); the vm20 recipes consume
//     it as the NetPremiumReserve floor.
//   DR (REQ-231): the CashFlowMethod prospective — PV(death claims) −
//     PV(premiums) on the vm20 reprojection at the flat NAER
//     (gross − default − expense, Constant strategy — dispatch @573), the
//     PV walk on the GMF-Projection sheet's vm20 columns; floors
//     [Zero, CSV, NPR]; NSL.
//   SR (REQ-232, DEC-204): the per-scenario values as blue engine inputs
//     and the CTE(70) calculator live over the full list (worst
//     ⌈(1−level)·N⌉ mean — aggregation.rs). Two modes:
//       - block GPVAD (recipe-path-gpvad PR-3, the default since then):
//         the inputs are the SCENARIO RESERVES (starting assets + the
//         greatest present value of accumulated deficiency on the block's
//         aggregate cash flow, VM-20 §5.B), the CTE ties to block_sr, and
//         the reported rows tie to the block components (block_npr /
//         block_dr / block_sr / block_reported). The roll-forward itself is
//         not transcribed — scenario 1's reserve is an engine input.
//       - per-policy NSLs (a run that opted out or predates the block
//         statistic): scenario 1's reserve LIVE — on a guaranteed-basis
//         recipe the scenario proxy leaves the AV walk unchanged, so the
//         live scenario's CFM chain IS the DR chain; the CTE ties to the
//         per-policy nsl and the reported rows to reported_*.
//   Reported (REQ-233): max(NPR, DR, SR) per reported_reserve_rule =
//     max_of, tied against the engine's components.

import (
	"fmt"

	"github.com/xuri/excelize/v2"
)

// scenario table layout (columns G..J, rows scenTableStart..).
const scenTableStart = 4

func buildVm20Sheet(f *excelize.File, st *styles, cfg *WorkbookConfig, projCols map[string]string) error {
	sheet := SheetVm20
	ri := cfg.Reserve
	v := ri.Vm20
	type row struct {
		r        int
		label    string
		formula  string
		basis    string // which components map the tie-out reads
		engine   string // component name ("" = no tie-out)
		name     string
		optional bool
	}
	// Block-GPVAD mode when the engine emitted scenario reserves
	// (recipe-path-gpvad PR-3); per-policy NSL mode otherwise.
	nsls := v.ScenarioReserves()
	gpvad := len(nsls) > 0
	if !gpvad {
		nsls = v.ScenarioNsls()
	}
	if len(nsls) == 0 {
		return fmt.Errorf("vm20 sheet: no scenario_i_reserve / scenario_i_nsl components for basis %s at month %d — the run predates the T-233 emission; re-run the golden reserve config",
			v.SrBasisName, ri.ValuationMonth)
	}
	srTie, repNpr, repDr, repSr, repSel := "nsl", "reported_npr", "reported_dr", "reported_sr", "selected"
	scenarioRow := row{r: 12, label: "SR live scenario (scenario 1) NSL — on a guaranteed-basis recipe the scenario proxy leaves the AV walk unchanged, so the live scenario's CFM chain IS the DR chain (DEC-204: mechanics live, inputs easily changed)",
		formula: "=Vm20DrNsl", basis: "sr", engine: "scenario_0_nsl"}
	if v.ProjectionBasis == "current" || (v.NaerStrategy != "" && v.NaerStrategy != "constant") {
		scenarioRow = row{r: 12, label: "SR scenario 1 NSL (engine input — under current/NGE + Vm20Treasury105, scenario 1 discounts at 1.05 × 1Y Treasury along its yield-curve path)",
			formula: fmt.Sprintf("=H%d", scenTableStart), basis: "sr", engine: "scenario_0_nsl"}
	}
	inputHeader := "NSL (engine, blue)"
	if gpvad {
		srTie, repNpr, repDr, repSr, repSel = "block_sr", "block_npr", "block_dr", "block_sr", "block_reported"
		scenarioRow = row{r: 12, label: "SR scenario 1 SCENARIO RESERVE = starting assets + greatest PV of accumulated deficiency on the block's aggregate cash flow (VM-20 §5.B; engine input — the roll-forward is not transcribed; recipe-path-gpvad PR-3)",
			formula: fmt.Sprintf("=H%d", scenTableStart), basis: "sr", engine: "scenario_0_reserve"}
		inputHeader = "scenario reserve (engine, blue)"
	}
	repDrFormula := "=Vm20DrNsl"
	if v.NaerStrategy != "" && v.NaerStrategy != "constant" {
		repDrFormula = "=H1"
	}

	if err := f.SetCellStr(sheet, "A1",
		fmt.Sprintf("VM20 — NPR / DR / SR(CTE %.0f) / reported max at the ValuationMonth input (bases %s, %s, %s). "+
			"NPR chain on NPR-Commutation; DR cash-flow walk on GMF-Projection's vm20 columns.",
			v.CteLevel*100, v.DrBasisName, v.SrBasisName, v.ReportedBasisName)); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return err
	}

	usd := `$#,##0.00`
	lockUsd, err := f.NewStyle(&excelize.Style{
		Protection: &excelize.Protection{Locked: true}, CustomNumFmt: &usd,
	})
	if err != nil {
		return err
	}
	engineStyle, err := f.NewStyle(&excelize.Style{
		Font:       &excelize.Font{Color: "0000CC"},
		Protection: &excelize.Protection{Locked: false}, CustomNumFmt: &usd,
	})
	if err != nil {
		return err
	}

	for col, h := range map[string]string{
		"A": "Stage (engine source in design §2.6)", "B": "Workbook formula",
		"C": "Engine (breakdown component)", "D": "|Δ|", "E": "Result",
	} {
		cell := col + "3"
		if err := f.SetCellStr(sheet, cell, h); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, cell, cell, st.tableHeader); err != nil {
			return err
		}
	}

	// The CSV floor — the floor's own lookup (dispatch @758), same
	// transcription as the Reserve sheet.
	fund := fmt.Sprintf("INDEX(%s!%s%d:%s%d,ValuationMonth)", SheetProjection,
		projCols["eom_av"], projDataStart, projCols["eom_av"], projDataStart+cfg.ProjectionMonths-1)
	csvFloor := fmt.Sprintf("=%s-VLOOKUP(INT(ValuationMonth/12)+1,SC_Sched,2,FALSE)*MAX(%s,0)", fund, fund)

	rows := []row{
		{r: 4, label: "NPR at v — prescribed-basis prospective (NPR-Commutation; E = 0, npr.rs @78)",
			formula: "=NprProspective", basis: "dr", engine: "floor_2", name: "Vm20Npr"},
		{r: 5, label: "NAER (= gross yield − default charge − expense charge; Constant strategy — dispatch @573)",
			formula: "=NaerGrossYield-NaerDefaultCharge-NaerExpenseCharge", name: "Naer"},
		{r: 6, label: "DR prospective at v (= Σ (death claims + surrender benefits + maturity endowment + expense − premiums) × v^k at NAER on the vm20 reprojection — GMF-Projection vm20 columns)",
			formula: "=DrProspective", basis: "dr", engine: "prospective_reserve", name: "Vm20Dr"},
		{r: 7, label: "DR floor 0 — Zero", formula: "=0", basis: "dr", engine: "floor_0"},
		{r: 8, label: "DR floor 1 — CSV (the floor's own lookup — dispatch @758)",
			formula: csvFloor, basis: "dr", engine: "floor_1"},
		{r: 9, label: "DR floor 2 — NPR", formula: "=Vm20Npr", basis: "dr", engine: "floor_2"},
		{r: 10, label: "DR (= max(prospective, floors); Unity adequacy, no offsets)",
			formula: "=MAX(B6,B7,B8,B9)", basis: "dr", engine: "nsl", name: "Vm20DrNsl"},
		scenarioRow,
		{r: 13, label: "CTE level (SR recipe aggregation.level)",
			formula: "=CteLevel", basis: "sr", engine: "cte_level"},
		{r: 14, label: "Worst-N count (= ⌈(1 − level) × N⌉ — aggregation.rs)",
			formula: fmt.Sprintf("=CEILING((1-CteLevel)*%d,1)", len(nsls)),
			basis:   "sr", engine: "cte_worst_n_count", name: "Vm20WorstN"},
		{r: 15, label: "SR — CTE over the per-scenario NSLs (mean of the worst-N; table at G:J)",
			formula: fmt.Sprintf("=AVERAGEIF(%s,\"<=\"&Vm20WorstN,%s)",
				fmt.Sprintf("I%d:I%d", scenTableStart, scenTableStart+len(nsls)-1),
				fmt.Sprintf("J%d:J%d", scenTableStart, scenTableStart+len(nsls)-1)),
			basis: "sr", engine: srTie, name: "Vm20Sr"},
		{r: 17, label: "Reported NPR", formula: "=Vm20Npr", basis: "reported", engine: repNpr},
		{r: 18, label: "Reported DR", formula: repDrFormula, basis: "reported", engine: repDr},
		{r: 19, label: "Reported SR", formula: "=Vm20Sr", basis: "reported", engine: repSr},
		{r: 20, label: "Reported reserve (= max(NPR, DR, SR) — reported_reserve_rule = max_of)",
			formula: "=MAX(B17,B18,B19)", basis: "reported", engine: repSel, name: "Vm20Reported"},
	}
	comps := func(basis string) map[string]float64 {
		switch basis {
		case "dr":
			return v.DrComponents
		case "sr":
			return v.SrComponents
		default:
			return v.ReportedComponents
		}
	}
	for _, rw := range rows {
		if err := f.SetCellStr(sheet, fmt.Sprintf("A%d", rw.r), rw.label); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, fmt.Sprintf("A%d", rw.r), fmt.Sprintf("A%d", rw.r), st.label); err != nil {
			return err
		}
		bc := fmt.Sprintf("B%d", rw.r)
		if err := f.SetCellFormula(sheet, bc, rw.formula); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, bc, bc, lockUsd); err != nil {
			return err
		}
		if rw.name != "" {
			if err := f.SetDefinedName(&excelize.DefinedName{
				Name: rw.name, RefersTo: fmt.Sprintf("%s!$B$%d", sheet, rw.r),
			}); err != nil {
				return err
			}
		}
		if rw.engine == "" {
			continue
		}
		ev, ok := comps(rw.basis)[rw.engine]
		if !ok {
			if !rw.optional {
				return fmt.Errorf("vm20 sheet: engine component %q missing on the %s basis at month %d",
					rw.engine, rw.basis, ri.ValuationMonth)
			}
			ev = 0
		}
		cc := fmt.Sprintf("C%d", rw.r)
		if err := f.SetCellFloat(sheet, cc, ev, -1, 64); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, cc, cc, engineStyle); err != nil {
			return err
		}
		if err := f.SetCellFormula(sheet, fmt.Sprintf("D%d", rw.r),
			fmt.Sprintf("=ABS(B%d-C%d)", rw.r, rw.r)); err != nil {
			return err
		}
		if err := f.SetCellFormula(sheet, fmt.Sprintf("E%d", rw.r),
			fmt.Sprintf(`=IF(D%d<=Tolerance,"PASS","FAIL")`, rw.r)); err != nil {
			return err
		}
	}

	// NPR structural invariant (like the alt-min twin: closed-form ≈ 0).
	if err := f.SetCellStr(sheet, "A22",
		"NPR at-issue invariant at the closed-form Beta (formula consistency — zero by construction)"); err != nil {
		return err
	}
	if err := f.SetCellFormula(sheet, "B22", "=NprInvariantResidual"); err != nil {
		return err
	}
	if err := f.SetCellFormula(sheet, "E22",
		`=IF(ABS(NprInvariantResidual)<=Tolerance,"PASS","FAIL")`); err != nil {
		return err
	}

	// Per-scenario table (blue engine inputs) + the worst-N helper. When
	// MultiTenorRollover evaluates reported DR bound to scenario 1's curve,
	// G1:H1 carries the scenario-bound reported DR input; in block-GPVAD mode
	// the block's starting assets sit at G2:H2 above the table.
	if v.NaerStrategy != "" && v.NaerStrategy != "constant" {
		if err := f.SetCellStr(sheet, "G1", "reported DR under scenario 1 (engine)"); err != nil {
			return err
		}
		if err := f.SetCellFloat(sheet, "H1", v.ReportedComponents[repDr], -1, 64); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, "H1", "H1", engineStyle); err != nil {
			return err
		}
	}
	if gpvad {
		if err := f.SetCellStr(sheet, fmt.Sprintf("G%d", scenTableStart-2), "block starting assets (engine)"); err != nil {
			return err
		}
		if err := f.SetCellFloat(sheet, fmt.Sprintf("H%d", scenTableStart-2), v.SrComponents["block_starting_assets"], -1, 64); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, fmt.Sprintf("H%d", scenTableStart-2), fmt.Sprintf("H%d", scenTableStart-2), engineStyle); err != nil {
			return err
		}
	}
	for col, h := range map[string]string{
		"G": "scenario", "H": inputHeader, "I": "k", "J": "k-th largest",
	} {
		cell := fmt.Sprintf("%s%d", col, scenTableStart-1)
		if err := f.SetCellStr(sheet, cell, h); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, cell, cell, st.tableHeader); err != nil {
			return err
		}
	}
	nslRange := fmt.Sprintf("H%d:H%d", scenTableStart, scenTableStart+len(nsls)-1)
	for i, nsl := range nsls {
		r := scenTableStart + i
		if err := f.SetCellInt(sheet, fmt.Sprintf("G%d", r), int64(i+1)); err != nil {
			return err
		}
		if err := f.SetCellFloat(sheet, fmt.Sprintf("H%d", r), nsl, -1, 64); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, fmt.Sprintf("H%d", r), fmt.Sprintf("H%d", r), engineStyle); err != nil {
			return err
		}
		if err := f.SetCellInt(sheet, fmt.Sprintf("I%d", r), int64(i+1)); err != nil {
			return err
		}
		if err := f.SetCellFormula(sheet, fmt.Sprintf("J%d", r),
			fmt.Sprintf("=LARGE(%s,I%d)", nslRange, r)); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, fmt.Sprintf("J%d", r), fmt.Sprintf("J%d", r), lockUsd); err != nil {
			return err
		}
	}

	// Sheet gate.
	if err := f.SetCellStr(sheet, "A24", "VM20 GATE (all rows)"); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A24", "A24", st.tableHeader); err != nil {
		return err
	}
	if err := f.SetCellFormula(sheet, "E24", `=IF(COUNTIF(E4:E22,"FAIL")=0,"PASS","FAIL")`); err != nil {
		return err
	}
	if err := f.SetDefinedName(&excelize.DefinedName{
		Name: "Vm20Gate", RefersTo: fmt.Sprintf("%s!$E$24", sheet),
	}); err != nil {
		return err
	}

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
	if err := f.SetConditionalFormat(sheet, "E4:E24", []excelize.ConditionalFormatOptions{
		{Type: "cell", Criteria: "equal to", Value: `"FAIL"`, Format: &failFmt},
		{Type: "cell", Criteria: "equal to", Value: `"PASS"`, Format: &passFmt},
	}); err != nil {
		return err
	}
	for _, w := range []struct {
		col   string
		width float64
	}{{"A", 78}, {"B", 16}, {"C", 16}, {"D", 12}, {"E", 9}, {"H", 16}, {"J", 16}} {
		if err := f.SetColWidth(sheet, w.col, w.col, w.width); err != nil {
			return err
		}
	}
	return protectSignalOnly(f, sheet)
}
