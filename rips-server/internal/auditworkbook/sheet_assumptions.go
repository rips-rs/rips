package auditworkbook

// sheet_assumptions.go — T-020: every scalar the registry templates reference
// becomes an Excel defined name over an unlocked blue input cell; the lookup
// tables become defined-name ranges. SpecifiedAmount, CreditedRate, and Tolerance are
// additionally highlighted yellow as the primary what-if levers. Everything
// else is locked and the sheet is protected (signal, not security).

import (
	"fmt"

	"github.com/xuri/excelize/v2"
)

// scalarDef is one named scalar input cell.
type scalarDef struct {
	name  string // Excel defined name (must match registry deps)
	label string
	value any
	key   bool   // yellow highlight (primary what-if lever)
	fmt   string // number format ("" = general)
	// locked renders the value as product INFORMATION (locked, black) —
	// not a what-if lever (e.g. the DB option: the registry's formulas
	// are authored for the product's option, so flipping the cell would
	// not change the sheet's arithmetic).
	locked bool
	// formula renders a LOCKED live-formula scalar instead of a value
	// (e.g. GmpAnnualized = GmpModal × PremiumMode); value is ignored.
	formula string
}

func buildAssumptionsSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig) error {
	sheet := SheetAssumptions
	if err := f.SetCellStr(sheet, "A1", "Assumptions — blue cells are unlocked inputs; yellow = primary what-if levers"); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return err
	}

	scalars := []scalarDef{
		{name: "SpecifiedAmount", label: "Specified amount", value: cfg.SpecifiedAmount, key: true, fmt: `$#,##0`},
		{name: "DbOptionInfo", label: "UL death benefit type (A = level: DB = max(specified amount, corridor×AV); B = increasing: DB = specified amount + AV)",
			value: cfg.DbOption, locked: true},
		{name: "IssueAge", label: "Issue age", value: cfg.IssueAge},
		{name: "AnnualPremium", label: "Annual premium", value: cfg.AnnualPremium, fmt: `$#,##0.00`},
		{name: "PremiumMode", label: "Premium mode (payments/yr)", value: cfg.PremiumMode},
		{name: "InitialAV", label: "Opening account value (new business = 0)", value: cfg.InitialAV, fmt: `$#,##0.00`},
		{name: "PremiumLoadPct", label: "Premium load (% of premium)", value: cfg.PremiumLoadPct, fmt: "0.00%"},
		{name: "PolicyFee", label: "Annual policy fee", value: cfg.PolicyFee, fmt: `$#,##0.00`},
		{name: "CreditedRate", label: "Credited rate (annual effective)", value: cfg.CreditedRate, key: true, fmt: "0.000%"},
		{name: "GuarRate", label: "Guaranteed rate (annual effective)", value: cfg.GuaranteedRate, fmt: "0.000%"},
		{name: "Tolerance", label: "Tie-out tolerance ($)", value: reg.GlobalTolerance, key: true, fmt: "0.00"},
		// workbook-solve-for T-120 scalars.
		{name: "LoanBalance", label: "Policy loan balance", value: cfg.LoanBalance, fmt: `$#,##0.00`},
		{name: "MaturityAge", label: "Maturity age (product; 2001 CSO limiting age default)", value: cfg.MaturityAge},
		{name: "ResidualTol", label: "Solve residual tolerance ($, DEC-105)", value: cfg.ResidualTol, fmt: "0.00"},
	}
	if cfg.Solve != nil {
		// The what-if lever driving the Solve-Projection sheet, seeded with
		// the engine's solved endowment premium.
		scalars = append(scalars, scalarDef{
			name: "SolvePremium", label: "Solve premium (drives Solve-Projection; seeded = engine solved)",
			value: cfg.Solve.SolvedPremium, key: true, fmt: `$#,##0.00`,
		})
	}
	if ri := cfg.Reserve; ri != nil {
		// workbook-reserve-validation scalars (design §2 / §4).
		scalars = append(scalars,
			scalarDef{name: "ValuationMonth", label: "Reserve demonstration month (DEC-205 what-if lever)",
				value: ri.ValuationMonth, key: true},
			scalarDef{name: "StatDiscount", label: "Statutory discount rate (bundle [discount].rate)",
				value: ri.DiscountRate, fmt: "0.000%"},
			scalarDef{name: "IpcAdj", label: "Immediate-claims adjustment in Cx (EndOfMonth = 1.0; mid-month = (1+i)^(1/24))",
				value: ri.IpcAdj, fmt: "0.000000"},
			scalarDef{name: "TargetPremium", label: "At-issue construct recurring annual premium (= SpecifiedAmount/100)",
				value: ri.TargetPremium, fmt: `$#,##0.00`},
			scalarDef{name: "GuarSeedPremium", label: "At-issue construct opening AV (= gross annual premium)",
				value: ri.SeedPremium, fmt: `$#,##0.00`},
			scalarDef{name: "GuarPremiumLoadPct", label: "Premium load, guaranteed basis",
				value: ri.GuarPremiumLoadPct, fmt: "0.00%"},
			scalarDef{name: "InnerHorizonMonths", label: "Inner-loop reprojection cap, months (ALM with_max_months — alm_setup @1299)",
				value: ri.InnerHorizonMonths},
		)
		if mr := ri.ModelReg; mr != nil {
			// ul-model-reg-gmf leg (PR-3): the GMP that funds the track.
			// GmpModal carries the engine's RAW f64 (the precision ruling —
			// display is formatted, the cell VALUE is never rounded); the
			// Layer-2 gate re-solve drives this cell.
			scalars = append(scalars,
				scalarDef{name: "GmpModal",
					label: fmt.Sprintf("GMP — level MODAL guaranteed maturity premium (basis %s; RAW f64, never rounded; drives GMP-Projection; seeded = engine solved)", mr.BasisName),
					value: mr.GmpModal, key: true, fmt: `$#,##0.000000`},
				scalarDef{name: "GmpAnnualized",
					label:   "GMP annualized (= GmpModal × PremiumMode; the deficiency gate compares /12 vs Beta)",
					formula: "=GmpModal*PremiumMode", fmt: `$#,##0.000000`},
				scalarDef{name: "GmpZeroSeed",
					label:  "GMP track opening AV (LevelModal opens at ZERO — the #175 in-cycle collection convention)",
					value:  0.0,
					locked: true},
				// xxx-axxx (T-431): the alt-min recursion's own GMP
				// (REQ-304; emitted alt_min_gmp_modal). Equals GmpModal on
				// table-COI products — carried separately so a product
				// that splits them renders correctly, and so the PR-4
				// gate can re-solve it independently.
				scalarDef{name: "AltMinGmpModal",
					label: "Alt-min GMP — level MODAL, alt-basis re-solve (REQ-304; RAW f64; drives AltMinGMP-Projection; seeded = engine alt_min_gmp_modal)",
					value: mr.AltMinGmpModal, key: true, fmt: `$#,##0.000000`},
				scalarDef{name: "AltMinGmpAnnualized",
					label:   "Alt-min GMP annualized (= AltMinGmpModal × PremiumMode)",
					formula: "=AltMinGmpModal*PremiumMode", fmt: `$#,##0.000000`},
				// The alt-min overlay + tabular floor inputs (the Model Reg
				// recipe's deficiency binding and floor stack).
				scalarDef{name: "AltMinDiscount", label: "Alt-min discount rate (deficiency bundle [discount].rate)",
					value: mr.AltMinDiscountRate, fmt: "0.000%"},
				scalarDef{name: "TabularFactor", label: "TabularCost floor factor (recipe floors stack; ≈ 1/24)",
					value: mr.TabularFactor, fmt: "0.00000"},
			)
		}
		if v := ri.Vm20; v != nil {
			// VM-20 leg (PR-4): NPR prescribed basis + DR NAER + SR CTE.
			scalars = append(scalars,
				scalarDef{name: "NprDiscount", label: "NPR prescribed discount rate (prescribed bundle [discount].rate)",
					value: v.PrescribedDiscountRate, fmt: "0.000%"},
				scalarDef{name: "NaerGrossYield", label: "NAER gross yield (recipe naer_config)",
					value: v.NaerGrossYield, fmt: "0.000%"},
				scalarDef{name: "NaerDefaultCharge", label: "NAER default charge (recipe naer_config)",
					value: v.NaerDefaultCharge, fmt: "0.000%"},
				scalarDef{name: "NaerExpenseCharge", label: "NAER expense charge (recipe naer_config)",
					value: v.NaerExpenseCharge, fmt: "0.000%"},
				scalarDef{name: "CteLevel", label: "SR CTE level (recipe aggregation.level)",
					value: v.CteLevel, fmt: "0.00"},
			)
			if v.ProjectionBasis == "current" && v.NgeTargetSpread != nil {
				scalars = append(scalars,
					scalarDef{name: "Vm20NgeSpread", label: "VM-20 NGE crediting spread (recipe nge_crediting.target_spread)",
						value: *v.NgeTargetSpread, fmt: "0.000%"},
					scalarDef{name: "Vm20CreditedRate", label: "VM-20 unbound NGE credited rate (= max(GuarRate, NAER − Vm20NgeSpread))",
						formula: "=MAX(GuarRate,NaerGrossYield-NaerDefaultCharge-NaerExpenseCharge-Vm20NgeSpread)", fmt: "0.000%"},
				)
			}
			if v.KeepInForce {
				// Reserves honour no-lapse guarantees: the DR reprojection
				// pays the keep-in-force premium (VM20-Projection).
				scalars = append(scalars,
					scalarDef{name: "BasicNlgMonths", label: "Basic no-lapse guarantee period, months (product [basic_no_lapse_guarantee])",
						value: v.BasicNlgMonths},
					scalarDef{name: "MinimumMonthlyPremium", label: "Minimum Monthly Premium (the policy's own, else the product table rate × face / 1,000)",
						value: v.MinimumMonthlyPremium, fmt: `$#,##0.00`},
				)
			}
		}
	}

	const scalarStart = 3
	if err := f.SetCellStr(sheet, "A2", "Scalars"); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A2", "A2", st.tableHeader); err != nil {
		return err
	}
	for i, sc := range scalars {
		row := scalarStart + i
		if err := f.SetCellStr(sheet, fmt.Sprintf("A%d", row), sc.label); err != nil {
			return err
		}
		cell := fmt.Sprintf("B%d", row)
		if sc.formula != "" {
			// Locked live-formula scalar (not an input).
			if err := f.SetCellFormula(sheet, cell, sc.formula); err != nil {
				return err
			}
			style := st.label
			if sc.fmt != "" {
				var err error
				if style, err = f.NewStyle(&excelize.Style{
					Protection:   &excelize.Protection{Locked: true},
					CustomNumFmt: &sc.fmt,
				}); err != nil {
					return err
				}
			}
			if err := f.SetCellStyle(sheet, cell, cell, style); err != nil {
				return err
			}
			if err := f.SetDefinedName(&excelize.DefinedName{
				Name:     sc.name,
				RefersTo: fmt.Sprintf("%s!$B$%d", sheet, row),
			}); err != nil {
				return err
			}
			continue
		}
		if err := f.SetCellValue(sheet, cell, sc.value); err != nil {
			return err
		}
		style := st.inputBlue
		if sc.key {
			style = st.inputKey
		}
		if sc.locked {
			style = st.label
		}
		if sc.fmt != "" && !sc.locked {
			var err error
			base := &excelize.Style{
				Font:         &excelize.Font{Color: "0000CC"},
				Protection:   &excelize.Protection{Locked: false},
				CustomNumFmt: &sc.fmt,
			}
			if sc.key {
				base.Fill = excelize.Fill{Type: "pattern", Pattern: 1, Color: []string{"FFF2AB"}}
			}
			if style, err = f.NewStyle(base); err != nil {
				return err
			}
		}
		if err := f.SetCellStyle(sheet, cell, cell, style); err != nil {
			return err
		}
		if err := f.SetDefinedName(&excelize.DefinedName{
			Name:     sc.name,
			RefersTo: fmt.Sprintf("%s!$B$%d", sheet, row),
		}); err != nil {
			return err
		}
	}

	// Lookup tables, side by side. Each is a two-column (key, rate) block
	// with a defined-name range so VLOOKUP({key}, Name, 2, FALSE) resolves.
	if err := writeAgeRateTable(f, st, "D", "COI_Table",
		"COI table (attained age → annual rate per $1,000; "+cfg.Gender+"/"+cfg.RiskClass+" issue "+fmt.Sprint(cfg.IssueAge)+")",
		cfg.COITable); err != nil {
		return err
	}
	if err := writeAgeRateTable(f, st, "G", "GPT_Table",
		"GPT corridor factors (attained age → applicable %)", cfg.GPTTable); err != nil {
		return err
	}

	// Policy-year tables span the LONGEST horizon any projection sheet runs
	// (the maturity-horizon Solve-Projection / Guar-Projection when present,
	// else the run horizon) so exact-match VLOOKUP resolves on every row of
	// every sheet.
	years := (cfg.ProjectionMonths + 11) / 12
	if cfg.Solve != nil || cfg.Reserve != nil {
		if sy := (cfg.SolveMonths() + 11) / 12; sy > years {
			years = sy
		}
	}

	// Unit-load schedule, hold-last expanded (the product TOML lists only
	// the graded head; the engine holds the last rate).
	sched := make([]AgeRate, years)
	for y := 1; y <= years; y++ {
		idx := y - 1
		if idx >= len(cfg.UnitLoadSchedule) {
			idx = len(cfg.UnitLoadSchedule) - 1
		}
		sched[y-1] = AgeRate{Age: y, Rate: cfg.UnitLoadSchedule[idx]}
	}
	if err := writeAgeRateTable(f, st, "J", "UnitLoad_Sched",
		"Unit load (policy year → per-$1,000 monthly; hold-last expanded)", sched); err != nil {
		return err
	}

	// Surrender-charge schedule (workbook-solve-for T-120): pct of BOM AV by
	// policy year, ZERO-FILLED beyond the product schedule (the engine's
	// unwrap_or(0.0) — deliberately NOT hold-last like the unit load).
	scSched := make([]AgeRate, years)
	for y := 1; y <= years; y++ {
		rate := 0.0
		if y-1 < len(cfg.SurrenderSchedule) {
			rate = cfg.SurrenderSchedule[y-1]
		}
		scSched[y-1] = AgeRate{Age: y, Rate: rate}
	}
	if err := writeAgeRateTable(f, st, "M", "SC_Sched",
		"Surrender charge (policy year → pct of BOM AV; zero beyond schedule)", scSched); err != nil {
		return err
	}

	if ri := cfg.Reserve; ri != nil {
		// Statutory valuation mortality — effective q_annual by policy year
		// (bundle adjustments applied at load; omega q = 1.0 beyond table
		// coverage). Drives the Commutation sheet's q columns.
		if err := writeAgeRateTable(f, st, "P", "StatMort_Table",
			"Valuation mortality (policy year → effective annual q; adjustments applied; omega beyond coverage)",
			ri.MortTable); err != nil {
			return err
		}
		// Guaranteed unit-load schedule, hold-last expanded like the
		// current-basis schedule.
		gul := make([]AgeRate, years)
		for y := 1; y <= years; y++ {
			idx := y - 1
			if idx >= len(ri.GuarUnitLoadSchedule) {
				idx = len(ri.GuarUnitLoadSchedule) - 1
			}
			gul[y-1] = AgeRate{Age: y, Rate: ri.GuarUnitLoadSchedule[idx]}
		}
		if err := writeAgeRateTable(f, st, "S", "GuarUnitLoad_Sched",
			"Unit load, guaranteed basis (policy year → per-$1,000 monthly; hold-last expanded)", gul); err != nil {
			return err
		}
		// Guaranteed-basis COI manual (xxx-axxx T-430): every guaranteed
		// track (Guar-Projection, GMP tracks, GMF-Projection) VLOOKUPs
		// this instead of COI_Table — identical values unless the product
		// splits the bases (the ULSG demo's 0.50× coi_ulsg_guar manual).
		if err := writeAgeRateTable(f, st, "AE", "GuarCOI_Table",
			"COI table, GUARANTEED basis (attained age → annual rate per $1,000; product basis=\"Guaranteed\" mapping)",
			ri.GuarCOITable); err != nil {
			return err
		}
		// Alt-min valuation mortality (the Model Reg chain's overlay):
		// bundle uplift applied with the engine's [0, 1] lookup clamp
		// (base_table.rs @181); omega beyond coverage like the statutory
		// table.
		if mr := ri.ModelReg; mr != nil {
			if err := writeAgeRateTable(f, st, "V", "AltMort_Table",
				"Alt-min valuation mortality (policy year → effective annual q; uplift clamped to 1.0; omega beyond coverage)",
				mr.AltMinMortTable); err != nil {
				return err
			}
		}
		if v := ri.Vm20; v != nil {
			// VM-20 prescribed mortality (PR-4): the NPR commutation's q AND
			// the vm20 reprojection's decrement (same bundle).
			if err := writeAgeRateTable(f, st, "Y", "VM20Mort_Table",
				"VM-20 prescribed mortality (policy year → effective annual q; adjustments applied; omega beyond coverage)",
				v.PrescribedMortTable); err != nil {
				return err
			}
			// The vm20 reprojection's lapse decrement — RAW table rates
			// (the bundle's ×0.85 §9 margin is NOT applied on the
			// composable inner-loop path: base_rate ignores the
			// adjustments vec — recorded finding); zero beyond coverage.
			if err := writeAgeRateTable(f, st, "AB", "VM20Lapse_Table",
				"VM-20 reprojection lapse (policy year → annual rate; RAW — §9 margin unapplied, see finding; zero beyond coverage)",
				v.LapseTable); err != nil {
				return err
			}
		}
	}

	for _, w := range []struct {
		col   string
		width float64
	}{{"A", 38}, {"B", 14}, {"D", 10}, {"E", 12}, {"G", 10}, {"H", 12}, {"J", 10}, {"K", 12}, {"M", 10}, {"N", 12}} {
		if err := f.SetColWidth(sheet, w.col, w.col, w.width); err != nil {
			return err
		}
	}
	return protectSignalOnly(f, sheet)
}

// writeAgeRateTable writes a (key, rate) table in two columns starting at
// startCol row 3, with an unlocked blue body and a workbook-level defined
// name over the body range.
func writeAgeRateTable(f *excelize.File, st *styles, startCol, name, caption string, rows []AgeRate) error {
	if len(rows) == 0 {
		return fmt.Errorf("table %s is empty", name)
	}
	sheet := SheetAssumptions
	valCol, err := nextColumn(startCol)
	if err != nil {
		return err
	}
	if err := f.SetCellStr(sheet, startCol+"2", caption); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, startCol+"2", startCol+"2", st.tableHeader); err != nil {
		return err
	}
	const bodyStart = 3
	for i, r := range rows {
		row := bodyStart + i
		if err := f.SetCellInt(sheet, fmt.Sprintf("%s%d", startCol, row), int64(r.Age)); err != nil {
			return err
		}
		if err := f.SetCellFloat(sheet, fmt.Sprintf("%s%d", valCol, row), r.Rate, -1, 64); err != nil {
			return err
		}
	}
	last := bodyStart + len(rows) - 1
	if err := f.SetCellStyle(sheet, fmt.Sprintf("%s%d", startCol, bodyStart),
		fmt.Sprintf("%s%d", valCol, last), st.inputBlue); err != nil {
		return err
	}
	return f.SetDefinedName(&excelize.DefinedName{
		Name: name,
		RefersTo: fmt.Sprintf("%s!$%s$%d:$%s$%d",
			sheet, startCol, bodyStart, valCol, last),
	})
}

func nextColumn(col string) (string, error) {
	n, err := excelize.ColumnNameToNumber(col)
	if err != nil {
		return "", err
	}
	return excelize.ColumnNumberToName(n + 1)
}
