package auditworkbook

// sheet_reserve.go — workbook-reserve-validation PR-2 (T-220..T-223) +
// PR-3 (T-230): the UL-CRVM chains on live formulas. The basic chain is the
// hybrid at-issue Alpha/Beta construct (`ul_crvm_no_deficiency`); the
// flexible-UL r-ratio, alt-min overlay and tabular floor ride the Model Reg
// chain (`ul_crvm_model_reg`, the GMP sheets). `ul_crvm_basic` and its
// reprojected r-ratio denominator were retired 2026-09-29.
//
//   Guar-Projection — the engine's at-issue statutory construct
//     (project_at_issue_path): opening AV = the policy's gross annual
//     premium, recurring premium = product target premium (face/100) at the
//     product mode, GUARANTEED charge elements and credited rate, no lapse,
//     maturity horizon. Rendered by the same registry with the guaranteed
//     defined-name remaps. Basis-invariant: the NPR twin reuses its DB
//     column (mortality/discount enter only the commutation).
//   Commutation — l / q_m / discount / Cx / reverse-cumulative sums / Ax /
//     annuity columns derived per flexible/commutation.rs, plus the
//     valuation-premium scalar block (Alpha, E, Beta, the at-issue
//     zero-reserve invariant — the Layer-1 residual).
//   VM20-Projection — the VM-20 DR reprojection and its cash-flow walk.
//   Reserve — the DEC-205 single-month demonstration: prospective reserve
//     at the blue ValuationMonth input (the engine's v<12 / v≥12 Beta
//     branch), unity r, floors [Zero, CSV], NSL for the basic chain, then
//     the Model Reg chain — each stage beside its emitted engine component,
//     |Δ|, PASS/FAIL.
//
// Faithfulness: every formula is authored from engine source (design §2
// anchors) and proven by the golden tie-outs — Alpha/Beta/E validate the
// whole at-issue path + commutation chain transitively (they are integrals
// over the full path).

import (
	"fmt"
	"strings"

	"github.com/xuri/excelize/v2"
)

const (
	// commDataStart is the first data row of the Commutation sheet; row r
	// holds commutation index t = r − commDataStart (t = 0 at issue).
	commDataStart = 5
	commHeaderRow = 4
)

// commCols returns the Commutation sheet's fixed column letters.
//
//	A t | B pol_yr | C q_annual | D q_m | E l | F disc | G DB | H Cx |
//	I CxDB | J revCxDB | K revCx | L Ax | M annuity_wl
var commCols = map[string]string{
	"t": "A", "pol_yr": "B", "q_annual": "C", "q_m": "D", "l": "E",
	"disc": "F", "db": "G", "cx": "H", "cxdb": "I", "revcxdb": "J",
	"revcx": "K", "ax": "L", "annuity_wl": "M",
}

func commCell(col string, t int) string {
	return fmt.Sprintf("%s%d", commCols[col], commDataStart+t)
}

func commRange(col string, tFrom, tTo int) string {
	return fmt.Sprintf("%s%d:%s%d", commCols[col], commDataStart+tFrom, commCols[col], commDataStart+tTo)
}

// guarRenames maps the registry's current-basis defined names onto the
// guaranteed at-issue construct's inputs (see file header).
func guarRenames() map[string]string {
	return map[string]string{
		"AnnualPremium":  "TargetPremium",
		"InitialAV":      "GuarSeedPremium",
		"PremiumLoadPct": "GuarPremiumLoadPct",
		"UnitLoad_Sched": "GuarUnitLoad_Sched",
		"CreditedRate":   "GuarRate",
		"COI_Table":      "GuarCOI_Table",
	}
}

// buildGuarProjectionSheet renders the guaranteed at-issue path to the
// maturity horizon and returns its QID → column map (the Commutation sheet
// links its DB column against it).
func buildGuarProjectionSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig) (map[string]string, error) {
	sheet := SheetGuarProjection
	order, err := reg.TopoOrder()
	if err != nil {
		return nil, err
	}
	months := cfg.SolveMonths()

	title := fmt.Sprintf("Guar-Projection — the at-issue statutory construct to maturity month %d "+
		"(opening AV = GuarSeedPremium; recurring premium = TargetPremium/PremiumMode; guaranteed elements; no lapse)", months)
	if err := f.SetCellStr(sheet, "A1", title); err != nil {
		return nil, err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return nil, err
	}

	ps := newProjStyles(f)
	cols, err := writeColumnSet(f, ps, st, reg, sheet, order, months, 1, guarRenames(), "")
	if err != nil {
		return nil, fmt.Errorf("guar projection: %w", err)
	}

	if err := f.SetPanes(sheet, &excelize.Panes{
		Freeze: true, XSplit: 3, YSplit: projHeaderRow,
		TopLeftCell: fmt.Sprintf("D%d", projDataStart), ActivePane: "bottomRight",
	}); err != nil {
		return nil, err
	}
	if err := protectSignalOnly(f, sheet); err != nil {
		return nil, err
	}
	return cols, nil
}

// buildGmpProjectionSheet renders the Model Reg GMP-funded at-issue track
// to maturity (T-330) and its scalars: GMF(v) — the per-contract EOM AV
// read AT the ValuationMonth (the r_ratio_gmf_track denominator; NOT the
// terminal read the old construct used) — and the GMP solve residual
// (CSV(T) − SpecifiedAmount with the never-negative-along-the-way guard,
// REQ-301). Returns the QID → column map for the GMP-Commutation sheet.
func buildGmpProjectionSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig) (map[string]string, error) {
	return buildGmpTrackSheet(f, st, reg, cfg, gmpTrackSpec{
		sheet:   SheetGmpProjection,
		annName: "GmpAnnualized",
		prefix:  "Gmp",
		title: "GMP-Projection — the Model Reg GMP-funded at-issue track to maturity month %d " +
			"(opens at ZERO AV; level modal premium = GmpModal collected in-cycle every payment boundary; " +
			"guaranteed elements; no lapse). GMF(v) = the per-contract EOM AV AT the ValuationMonth.",
	})
}

// buildAltMinGmpProjectionSheet renders the ALT-MIN chain's GMP-funded
// track (xxx-axxx T-431): same construct, funded by the alt-basis
// re-solved GMP (AltMinGmpModal — REQ-304). The per-contract AV walk is
// identical to the basic GMP track whenever AltMinGmpModal = GmpModal
// (table-COI products); the sheet exists so the alt chain is live
// end-to-end and so a product that splits the solves renders correctly.
func buildAltMinGmpProjectionSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig) (map[string]string, error) {
	return buildGmpTrackSheet(f, st, reg, cfg, gmpTrackSpec{
		sheet:   SheetAltMinGmpProjection,
		annName: "AltMinGmpAnnualized",
		prefix:  "AltGmp",
		title: "AltMinGMP-Projection — the ALT-MIN chain's GMP-funded track to maturity month %d " +
			"(REQ-304: the alt-min recursion re-solves its own GMP; the track's guaranteed mechanics are " +
			"basis-independent, so this equals the GMP track whenever AltMinGmpModal = GmpModal). " +
			"GMF_alt(v) = the per-contract EOM AV AT the ValuationMonth.",
	})
}

// gmpTrackSpec parameterizes the GMP-funded track builder over the basic
// (Gmp*) and alt-min (AltGmp*) chains.
type gmpTrackSpec struct {
	sheet   string
	annName string // AnnualPremium rename (the modal premium × mode name)
	prefix  string // scalar defined-name prefix
	title   string // fmt string with one %d (maturity months)
}

func buildGmpTrackSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig, spec gmpTrackSpec) (map[string]string, error) {
	sheet := spec.sheet
	order, err := reg.TopoOrder()
	if err != nil {
		return nil, err
	}
	months := cfg.SolveMonths()

	if err := f.SetCellStr(sheet, "A1", fmt.Sprintf(spec.title, months)); err != nil {
		return nil, err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return nil, err
	}

	renames := map[string]string{
		"AnnualPremium":  spec.annName,
		"InitialAV":      "GmpZeroSeed",
		"PremiumLoadPct": "GuarPremiumLoadPct",
		"UnitLoad_Sched": "GuarUnitLoad_Sched",
		"CreditedRate":   "GuarRate",
		"COI_Table":      "GuarCOI_Table",
	}
	ps := newProjStyles(f)
	cols, err := writeColumnSet(f, ps, st, reg, sheet, order, months, 1, renames, "")
	if err != nil {
		return nil, fmt.Errorf("gmp track (%s): %w", sheet, err)
	}

	usd := `$#,##0.00`
	lockUsd, err := ps.styleFor(usd, false)
	if err != nil {
		return nil, err
	}
	labelCol, err := excelize.ColumnNumberToName(len(order) + 2)
	if err != nil {
		return nil, err
	}
	valueCol, err := excelize.ColumnNumberToName(len(order) + 3)
	if err != nil {
		return nil, err
	}
	eomRange := fmt.Sprintf("%s%d:%s%d", cols["eom_av"], projDataStart, cols["eom_av"], projDataStart+months-1)
	pfx := spec.prefix
	scalars := []struct {
		row     int
		label   string
		formula string
		name    string
	}{
		{5, "GMF(v) — per-contract EOM AV at ValuationMonth (the r_ratio_gmf_track denominator)",
			fmt.Sprintf("=INDEX(%s,ValuationMonth)", eomRange), pfx + "TrackGmfAtV"},
		{6, "CSV at maturity (surrender charge long expired ⇒ CSV = AV)",
			fmt.Sprintf("=%s", projCell(cols, "surrender_value", months)), pfx + "CsvAtMaturity"},
		{7, "Min EOM AV over the track (the never-negative constraint, REQ-301)",
			fmt.Sprintf("=MIN(%s)", eomRange), pfx + "MinEomAv"},
		{8, "GMP solve residual (= CSV(T) − SpecifiedAmount; −SpecifiedAmount when the track dips negative — the effective-residual rule)",
			fmt.Sprintf("=IF(%sMinEomAv<0,-SpecifiedAmount,%sCsvAtMaturity-SpecifiedAmount)", pfx, pfx), pfx + "SolveResidual"},
	}
	for _, s := range scalars {
		label := fmt.Sprintf("%s%d", labelCol, s.row)
		if err := f.SetCellStr(sheet, label, s.label); err != nil {
			return nil, err
		}
		if err := f.SetCellStyle(sheet, label, label, st.label); err != nil {
			return nil, err
		}
		cell := fmt.Sprintf("%s%d", valueCol, s.row)
		if err := f.SetCellFormula(sheet, cell, s.formula); err != nil {
			return nil, err
		}
		if err := f.SetCellStyle(sheet, cell, cell, lockUsd); err != nil {
			return nil, err
		}
		if err := f.SetDefinedName(&excelize.DefinedName{
			Name: s.name, RefersTo: fmt.Sprintf("'%s'!$%s$%d", sheet, valueCol, s.row),
		}); err != nil {
			return nil, err
		}
	}
	if err := f.SetColWidth(sheet, labelCol, labelCol, 72); err != nil {
		return nil, err
	}

	if err := f.SetPanes(sheet, &excelize.Panes{
		Freeze: true, XSplit: 3, YSplit: projHeaderRow,
		TopLeftCell: fmt.Sprintf("D%d", projDataStart), ActivePane: "bottomRight",
	}); err != nil {
		return nil, err
	}
	if err := protectSignalOnly(f, sheet); err != nil {
		return nil, err
	}
	return cols, nil
}

// commSheetSpec parameterizes the commutation builder over the two bases
// (T-230): the basic statutory stack and its alt-min (1980 CSO proxy) twin.
type commSheetSpec struct {
	sheet     string
	title     string
	mortTable string // q_annual VLOOKUP table defined name
	discount  string // discount-rate defined name
	prefix    string // scalar defined-name prefix ("Crvm", "AltMin")
	// dbSheet is the projection sheet supplying the DB column (default
	// Guar-Projection; the ul-model-reg-gmf stack reads the GMP track —
	// DEC-304, so a corridor bind on the GMP-funded fund would flow into
	// this commutation automatically).
	dbSheet string
	// betaInput adds the engine-Beta input + Layer-2 solve rows (basic
	// only; the alt-min basis has no engine-emitted Beta — its recursive
	// dispatch re-solves Alpha/Beta on the alt-min commutation, which the
	// closed form reproduces).
	betaInput *float64
	// withProspective adds the ValuationMonth prospective scalars (alt-min
	// and NPR twins; the basic prospective lives on the Reserve sheet rows).
	withProspective bool
	// zeroExpenseAllowance renders E = 0 (the VM-20 §3 NPR basis is a pure
	// net premium — npr.rs::compute_npr @90).
	zeroExpenseAllowance bool
}

// buildCommutationSheet renders the BASIC commutation columns (T-221) and
// valuation-premium scalar block (T-222). guarCols is the Guar-Projection
// QID → column map (the DB source).
func buildCommutationSheet(f *excelize.File, st *styles, cfg *WorkbookConfig, guarCols map[string]string) error {
	beta := cfg.Reserve.EngineBeta
	return buildCommutationSheetFrom(f, st, cfg, guarCols, commSheetSpec{
		sheet: SheetCommutation,
		title: "Commutation — derived from the Guar-Projection path per flexible/commutation.rs " +
			"(t = 0 at issue; Cx[t] = l[t]·q_m[t]·disc[t]·IpcAdj; Ax via reverse-cumulative Cx)",
		mortTable: "StatMort_Table",
		discount:  "StatDiscount",
		prefix:    "Crvm",
		betaInput: &beta,
	})
}

// buildNprCommutationSheet renders the VM-20 NPR prescribed-basis twin
// (PR-4, T-232): the same live column shapes on the prescribed mortality and
// discount, E = 0 (npr.rs @90), and the ValuationMonth prospective — the
// NPR the vm20 recipes' NetPremiumReserve floor consumes (dispatch @836:
// the NPR at-issue path projects under prescribed assumptions; the AV/DB
// walk is basis-invariant so the Guar-Projection DB column serves here too).
func buildNprCommutationSheet(f *excelize.File, st *styles, cfg *WorkbookConfig, guarCols map[string]string) error {
	return buildCommutationSheetFrom(f, st, cfg, guarCols, commSheetSpec{
		sheet: SheetNprCommutation,
		title: "NPR-Commutation — the VM-20 §3 net premium reserve's prescribed-basis stack (prescribed mortality + " +
			"discount; E = 0; same DB path — the at-issue walk is basis-invariant)",
		mortTable:            "VM20Mort_Table",
		discount:             "NprDiscount",
		prefix:               "Npr",
		withProspective:      true,
		zeroExpenseAllowance: true,
	})
}

// buildGmpCommutationSheet renders the ul-model-reg-gmf commutation stack
// (T-331): the same live column shapes on the STATUTORY mortality and
// discount (the model-reg basis shares the statutory bundle — enforced by
// LoadModelRegInputs), but the DB path comes from the GMP-FUNDED track
// (DEC-304 — the at-issue Alpha/Beta path is GMP-funded; on the golden the
// corridor never binds so Alpha/Beta/E equal the basic stack's, and this
// sheet PROVES that equivalence live rather than assuming it). Carries the
// ValuationMonth prospective the Model Reg reserve rows consume.
func buildGmpCommutationSheet(f *excelize.File, st *styles, cfg *WorkbookConfig, gmpCols map[string]string) error {
	return buildCommutationSheetFrom(f, st, cfg, gmpCols, commSheetSpec{
		sheet: SheetGmpCommutation,
		title: "GMP-Commutation — the Model Reg stack (statutory mortality/discount; DB from the GMP-FUNDED track, " +
			"DEC-304; Alpha/Beta/E equal the basic stack when the corridor never binds — proven live here)",
		mortTable:       "StatMort_Table",
		discount:        "StatDiscount",
		prefix:          "Gmp",
		withProspective: true,
		dbSheet:         SheetGmpProjection,
	})
}

// buildAltMinGmpCommutationSheet renders the ALT-MIN chain's commutation
// stack (xxx-axxx T-431): the alt-min mortality (1980 CSO proxy) and
// discount over the DB path of the ALT GMP-funded track — the stack the
// alt-min recursion's prospective/CRVM actually computes on (REQ-304 /
// REQ-420: alt_min_prospective_reserve = AltGmpProspective ties live).
func buildAltMinGmpCommutationSheet(f *excelize.File, st *styles, cfg *WorkbookConfig, altGmpCols map[string]string) error {
	return buildCommutationSheetFrom(f, st, cfg, altGmpCols, commSheetSpec{
		sheet: SheetAltMinGmpCommutation,
		title: "AltMinGMP-Commutation — the alt-min chain's stack (alt-min mortality/discount; DB from the " +
			"ALT GMP-funded track — the REQ-304 recursion's own commutation, rendered live)",
		mortTable:       "AltMort_Table",
		discount:        "AltMinDiscount",
		prefix:          "AltGmp",
		withProspective: true,
		dbSheet:         SheetAltMinGmpProjection,
	})
}

func buildCommutationSheetFrom(f *excelize.File, st *styles, cfg *WorkbookConfig, guarCols map[string]string, spec commSheetSpec) error {
	sheet := spec.sheet
	n := cfg.SolveMonths() // commutation indices t = 0 .. n−1
	dbSheet := spec.dbSheet
	if dbSheet == "" {
		dbSheet = SheetGuarProjection
	}

	if err := f.SetCellStr(sheet, "A1", spec.title); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return err
	}

	headers := []string{"t", "pol_yr", "q_annual", "q_m", "l", "disc", "DB_at_issue",
		"Cx", "Cx·DB", "Σ≥t Cx·DB", "Σ≥t Cx", "Ax", "annuity_wl"}
	for i, h := range headers {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cell := fmt.Sprintf("%s%d", letter, commHeaderRow)
		if err := f.SetCellStr(sheet, cell, h); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, cell, cell, st.tableHeader); err != nil {
			return err
		}
	}

	ps := newProjStyles(f)
	rate := "0.000000000"
	usd := `$#,##0.00`
	lockPlain, err := ps.styleFor("", false)
	if err != nil {
		return err
	}
	lockRate, err := ps.styleFor(rate, false)
	if err != nil {
		return err
	}
	lockUsd, err := ps.styleFor(usd, false)
	if err != nil {
		return err
	}

	set := func(col string, t int, formula string, style int) error {
		cell := commCell(col, t)
		if err := f.SetCellFormula(sheet, cell, formula); err != nil {
			return err
		}
		return f.SetCellStyle(sheet, cell, cell, style)
	}

	for t := 0; t < n; t++ {
		// t is the one literal column (row position — same convention as
		// the Projection sheet's month index).
		tc := commCell("t", t)
		if err := f.SetCellInt(sheet, tc, int64(t)); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, tc, tc, lockPlain); err != nil {
			return err
		}
		// pol_yr of month t+1 = floor(t/12) + 1.
		if err := set("pol_yr", t, fmt.Sprintf("=INT(%s/12)+1", tc), lockPlain); err != nil {
			return err
		}
		if err := set("q_annual", t,
			fmt.Sprintf("=VLOOKUP(%s,%s,2,FALSE)", commCell("pol_yr", t), spec.mortTable), lockRate); err != nil {
			return err
		}
		// Constant-force monthly conversion with the engine's omega clamp.
		if err := set("q_m", t,
			fmt.Sprintf("=IF(%s>=1,1,1-(1-%s)^(1/12))", commCell("q_annual", t), commCell("q_annual", t)), lockRate); err != nil {
			return err
		}
		// l[0] = 1; l[t] = l[t−1]·(1 − q_m[t−1]).
		lf := "=1"
		if t > 0 {
			lf = fmt.Sprintf("=%s*(1-%s)", commCell("l", t-1), commCell("q_m", t-1))
		}
		if err := set("l", t, lf, lockRate); err != nil {
			return err
		}
		if err := set("disc", t, fmt.Sprintf("=(1+%s)^(-%s/12)", spec.discount, tc), lockRate); err != nil {
			return err
		}
		// DB at issue for month t+1 — the source projection sheet's
		// death_benefit row (Guar-Projection, or the GMP track for the
		// ul-model-reg-gmf stack).
		if err := set("db", t,
			fmt.Sprintf("='%s'!%s", dbSheet, projCell(guarCols, "death_benefit", t+1)), lockUsd); err != nil {
			return err
		}
		if err := set("cx", t,
			fmt.Sprintf("=%s*%s*%s*IpcAdj", commCell("l", t), commCell("q_m", t), commCell("disc", t)), lockRate); err != nil {
			return err
		}
		if err := set("cxdb", t,
			fmt.Sprintf("=%s*%s", commCell("cx", t), commCell("db", t)), lockUsd); err != nil {
			return err
		}
		// Reverse-cumulative sums: downward references are ordinary Excel
		// dependencies (no circularity) — the calc engine orders them.
		rcd := fmt.Sprintf("=%s", commCell("cxdb", t))
		rc := fmt.Sprintf("=%s", commCell("cx", t))
		if t < n-1 {
			rcd = fmt.Sprintf("=%s+%s", commCell("cxdb", t), commCell("revcxdb", t+1))
			rc = fmt.Sprintf("=%s+%s", commCell("cx", t), commCell("revcx", t+1))
		}
		if err := set("revcxdb", t, rcd, lockUsd); err != nil {
			return err
		}
		if err := set("revcx", t, rc, lockRate); err != nil {
			return err
		}
		// l = 0 guard (xxx-axxx T-441 finding): a clamped q = 1 (the
		// alt-min ×1.50 uplift near omega) zeroes survivorship, and the
		// commutation is undefined past extinction — blank, not #DIV/0!
		// (the valuation-month INDEX reads never reach these rows).
		if err := set("ax", t,
			fmt.Sprintf("=IF(%s=0,\"\",%s/%s)", commCell("l", t), commCell("revcx", t), commCell("l", t)), lockRate); err != nil {
			return err
		}
		// Finite-horizon annuity-due identity (commutation.rs):
		//   annuity_wl[t] = (1 − Ax[t] − ₙEₓ[t]) / d_m,  ₙEₓ[t] = (l[n]/l[t])·v^(n−t)
		// with l[n] = l[n−1]·(1−q_m[n−1]) and v^(n−t) = disc[n]/disc[t],
		// disc[n] = disc[n−1]·v (the columns stop at t = n−1). The
		// pure-endowment term is exactly 0 at the 2001 CSO limiting age
		// (q_m[n−1] = 1 ⇒ l[n] = 0) — every maturity-121 golden — and was
		// missing from the transcription until the maturity-95 golden
		// (ul_maturity_demo) put Beta 55 dollars low.
		lN := fmt.Sprintf("%s*(1-%s)", commCell("l", n-1), commCell("q_m", n-1))
		discN := fmt.Sprintf("%s*(1+%s)^(-1/12)", commCell("disc", n-1), spec.discount)
		if err := set("annuity_wl", t,
			fmt.Sprintf("=IF(%s=0,\"\",(1-%s-(%s/%s)*(%s/%s))/%sDm)",
				commCell("l", t), commCell("ax", t), lN, commCell("l", t), discN, commCell("disc", t), spec.prefix), lockRate); err != nil {
			return err
		}
	}

	// ── Valuation-premium scalar block (T-222) ─────────────────────────
	// Rows in columns P (label) / Q (value). All engine-source anchors in
	// design §2.3; the at-issue zero-reserve invariant is the Layer-1
	// residual.
	type scalar struct {
		row     int
		label   string
		formula string
		value   any
		input   bool
		name    string
	}
	p := spec.prefix
	// annuity_19pay[12] = Σ_{s=12..239} v^(s−12)·l[s]/l[12]
	//                   = Σ (disc[s]·l[s]) / (disc[12]·l[12]).
	ann19 := fmt.Sprintf("=SUMPRODUCT(%s,%s)/(%s*%s)",
		commRange("disc", 12, 239), commRange("l", 12, 239),
		commCell("disc", 12), commCell("l", 12))
	scalars := []scalar{
		{row: 5, label: "d_m (monthly discount rate, annuity-due)",
			formula: fmt.Sprintf("=1-1/(1+%s)^(1/12)", spec.discount), name: p + "Dm"},
		{row: 6, label: "PV(B) at issue (= Σ Cx·DB + the pure endowment l[n]·v^n·M — commutation.rs pv_benefits_at_issue)",
			formula: fmt.Sprintf("=%s+%sEndowPv", commCell("revcxdb", 0), p), name: p + "PvDbTotal"},
		{row: 7, label: "Alpha = PV of year-1 expected deaths",
			formula: fmt.Sprintf("=%s-%s", commCell("revcxdb", 0), commCell("revcxdb", 12)), name: p + "Alpha"},
		{row: 8, label: "PV_DB_year-2+ (at issue)",
			formula: "=" + commCell("revcxdb", 12), name: p + "PvDbY2"},
		{row: 9, label: "19-pay temporary annuity-due at start of year 2",
			formula: ann19, name: p + "Ann19"},
		{row: 10, label: "E — UL-CRVM 1980 expense allowance (= PV_DB_y2+ × 0.025 + ann19 × 2.00)",
			formula: fmt.Sprintf("=%sPvDbY2*0.025+%sAnn19*2", p, p), name: p + "ExpAllow"},
	}
	if spec.zeroExpenseAllowance {
		scalars[len(scalars)-1] = scalar{row: 10,
			label:   "E — expense allowance (VM-20 §3 NPR: pure net premium, E = 0 — npr.rs @90)",
			formula: "=0", name: p + "ExpAllow"}
	}
	scalars = append(scalars,
		scalar{row: 11, label: "annuity_y2_at_issue (= annuity_wl[12] × l[12]/l[0] × v^12)",
			formula: fmt.Sprintf("=%s*%s*%s", commCell("annuity_wl", 12), commCell("l", 12), commCell("disc", 12)),
			name:    p + "AnnuityY2"},
		scalar{row: 12, label: "Beta (closed form: (PV_DB_y2+ + EndowPv − E) / annuity_y2_at_issue — valuation_premium.rs solve_two_tier_alpha_beta)",
			formula: fmt.Sprintf("=(%sPvDbY2+%sEndowPv-%sExpAllow)/%sAnnuityY2", p, p, p, p), name: p + "BetaClosed"},
		// Pure endowment (rows 18–19, past every basis-specific row): the
		// per-survivor maturity benefit M is the source projection's
		// per-contract EOM AV at the maturity month n; its at-issue PV is
		// l[n]·disc[n]·M with l[n] = l[n−1]·(1−q_m[n−1]) and disc[n] =
		// disc[n−1]·v (the sheet's columns stop at t = n−1). Exactly 0 at
		// the 2001 CSO limiting age (q_m[n−1] = 1 ⇒ l[n] = 0) — the pinned
		// goldens — and live on a maturity-95 product (ul_maturity_demo).
		scalar{row: 18, label: "M — per-survivor maturity benefit (= MAX(0, source projection per-contract EOM AV at month n): an exhausted guaranteed track endows nothing; commutation.rs maturity_value)",
			formula: fmt.Sprintf("=MAX(0,'%s'!%s)", dbSheet, projCell(guarCols, "eom_av", n)), name: p + "MaturityValue"},
		scalar{row: 19, label: "EndowPv — pure endowment at issue (= l[n]·disc[n]·M; commutation.rs pv_maturity_benefit_at_issue)",
			formula: fmt.Sprintf("=%s*(1-%s)*%s*(1+%s)^(-1/12)*%sMaturityValue",
				commCell("l", n-1), commCell("q_m", n-1), commCell("disc", n-1), spec.discount, p),
			name: p + "EndowPv"},
	)
	if spec.betaInput != nil {
		scalars = append(scalars,
			scalar{row: 13, label: "Beta input (blue; seeded = the ENGINE's solved Beta — drive with Goal Seek / the gate re-solver)",
				value: *spec.betaInput, input: true, name: p + "BetaInput"},
			scalar{row: 14, label: "Invariant at the closed-form Beta (zero by construction)",
				formula: fmt.Sprintf("=%sPvDbTotal-%sAlpha-%sBetaClosed*%sAnnuityY2-%sExpAllow", p, p, p, p, p)},
			scalar{row: 15, label: "At-issue zero-reserve invariant at Beta input (LAYER-1 RESIDUAL: ≈ 0 at the engine's Beta)",
				formula: fmt.Sprintf("=%sPvDbTotal-%sAlpha-%sBetaInput*%sAnnuityY2-%sExpAllow", p, p, p, p, p),
				name:    p + "InvariantResidual"},
			scalar{row: 16, label: "Beta solve residual (negated invariant — increasing in Beta; root = Beta*)",
				formula: fmt.Sprintf("=%sAlpha+%sBetaInput*%sAnnuityY2+%sExpAllow-%sPvDbTotal", p, p, p, p, p),
				name:    "BetaSolveResidual"},
		)
	} else {
		// No engine-emitted Beta on this basis: the recursive alt-min
		// dispatch re-solves Alpha/Beta on this commutation, which the
		// closed form reproduces; the invariant at the closed form is zero
		// by construction (a formula-consistency check, not an engine tie).
		scalars = append(scalars,
			scalar{row: 13, label: "Invariant at the closed-form Beta (zero by construction — formula consistency)",
				formula: fmt.Sprintf("=%sPvDbTotal-%sAlpha-%sBetaClosed*%sAnnuityY2-%sExpAllow", p, p, p, p, p),
				name:    p + "InvariantResidual"},
		)
	}
	if spec.withProspective {
		// The alt-min prospective at the ValuationMonth — the reserve the
		// deficiency overlay compares (pre-floor crvm = r_alt × this; the
		// v<12 / v≥12 Beta branch mirrors the Reserve sheet's basic rows).
		idx := func(col string) string {
			return fmt.Sprintf("INDEX(%s,ValuationMonth+1)", commRange(col, 0, n-1))
		}
		scalars = append(scalars,
			scalar{row: 14, label: "PV at v of future benefits (alt-min basis; = (Σ≥v Cx·DB + EndowPv) / (l[v]·disc[v]))",
				formula: fmt.Sprintf("=(%s+%sEndowPv)/(%s*%s)", idx("revcxdb"), p, idx("l"), idx("disc")),
				name:    p + "PvDbAtV"},
			scalar{row: 15, label: "PV at v of future Beta receipts (closed-form Beta; v<12: from month 12; v≥12: annuity from v)",
				formula: fmt.Sprintf("=IF(ValuationMonth<12,%sBetaClosed*%s*(%s/%s)*(%s/%s),%sBetaClosed*%s)",
					p, commCell("annuity_wl", 12), commCell("l", 12), idx("l"),
					commCell("disc", 12), idx("disc"), p, idx("annuity_wl")),
				name: p + "PvBetaAtV"},
			scalar{row: 16, label: "Prospective reserve at v (alt-min basis)",
				formula: fmt.Sprintf("=%sPvDbAtV-%sPvBetaAtV", p, p),
				name:    p + "Prospective"},
		)
	}
	inputUsd, err := f.NewStyle(&excelize.Style{
		Font:         &excelize.Font{Color: "0000CC"},
		Protection:   &excelize.Protection{Locked: false},
		CustomNumFmt: &usd,
	})
	if err != nil {
		return err
	}
	for _, s := range scalars {
		label := fmt.Sprintf("P%d", s.row)
		if err := f.SetCellStr(sheet, label, s.label); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, label, label, st.label); err != nil {
			return err
		}
		cell := fmt.Sprintf("Q%d", s.row)
		if s.formula != "" {
			if err := f.SetCellFormula(sheet, cell, s.formula); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cell, cell, lockUsd); err != nil {
				return err
			}
		} else {
			if err := f.SetCellValue(sheet, cell, s.value); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cell, cell, inputUsd); err != nil {
				return err
			}
		}
		if s.name != "" {
			// Quoted sheet reference — required for hyphenated names
			// (NPR-Commutation).
			if err := f.SetDefinedName(&excelize.DefinedName{
				Name: s.name, RefersTo: fmt.Sprintf("'%s'!$Q$%d", sheet, s.row),
			}); err != nil {
				return err
			}
		}
	}
	if err := f.SetColWidth(sheet, "P", "P", 88); err != nil {
		return err
	}
	if err := f.SetColWidth(sheet, "Q", "Q", 16); err != nil {
		return err
	}

	if err := f.SetPanes(sheet, &excelize.Panes{
		Freeze: true, YSplit: commHeaderRow,
		TopLeftCell: fmt.Sprintf("A%d", commDataStart), ActivePane: "bottomLeft",
	}); err != nil {
		return err
	}
	return protectSignalOnly(f, sheet)
}

// vm20Renames maps the registry's defined names onto the ValuationMonth-
// anchored DR reprojection (project_reprojected_path): when the DR recipe
// runs on projection_basis = "current" (#300 / WS-7), charges and COI stay
// on the current-basis definitions while InitialAV binds to Vm20SeedAV and
// CreditedRate binds to Vm20CreditedRate (when nge_crediting is active); on
// projection_basis = "guaranteed" it maps onto the guaranteed elements.
func vm20Renames(v *Vm20Inputs) map[string]string {
	if v != nil && v.ProjectionBasis == "current" {
		m := map[string]string{
			"InitialAV": "Vm20SeedAV",
		}
		if v.NgeTargetSpread != nil {
			m["CreditedRate"] = "Vm20CreditedRate"
		}
		return m
	}
	return map[string]string{
		"InitialAV":      "Vm20SeedAV",
		"PremiumLoadPct": "GuarPremiumLoadPct",
		"UnitLoad_Sched": "GuarUnitLoad_Sched",
		"CreditedRate":   "GuarRate",
		"COI_Table":      "GuarCOI_Table",
	}
}

// buildVm20ProjectionSheet renders the VM-20 DR reprojection anchored at
// the ValuationMonth: the engine's project_reprojected_path marches the
// OUTER state (opening AV = the outer EOM AV at v) under the vm20 basis's
// elements (current + NGE or guaranteed), and the DR's cash-flow walk runs on
// its AV/DB columns under the basis's joint mortality + lapse decrement. The
// sheet also carried the retired `r_ratio_flex_ul` denominator (its last live
// pool EOM AV, as "GMF-Projection") until 2026-09-29.
func buildVm20ProjectionSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig, projCols map[string]string) error {
	sheet := SheetVm20Projection
	order, err := reg.TopoOrder()
	if err != nil {
		return err
	}
	months := cfg.SolveMonths()

	if err := f.SetCellStr(sheet, "A1",
		"VM20-Projection — the VM-20 DR reprojection anchored at ValuationMonth (opening AV = the outer EOM AV; "+
			"current/NGE or guaranteed elements per recipe projection_basis); the DR cash-flow walk runs on its "+
			"columns under the joint mortality + lapse decrement, to BOM inforce < 1E-12, AV < 0, or "+
			"min(maturity, InnerHorizonMonths — the ALM's inner-loop cap)"); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return err
	}

	ps := newProjStyles(f)
	cols, err := writeColumnSet(f, ps, st, reg, sheet, order, months, 1, vm20Renames(cfg.Reserve.Vm20), "")
	if err != nil {
		return fmt.Errorf("vm20 projection: %w", err)
	}

	// The month column carries the ACTUAL policy month (ValuationMonth + i)
	// so every policy-year / attained-age / fee-timing formula sees the
	// true month — the one deliberate departure from the literal index.
	int0 := "0"
	moStyle, err := ps.styleFor(int0, false)
	if err != nil {
		return err
	}
	for m := 1; m <= months; m++ {
		cell := projCell(cols, "mo", m)
		if err := f.SetCellFormula(sheet, cell, fmt.Sprintf("=ValuationMonth+%d", m)); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, cell, cell, moStyle); err != nil {
			return err
		}
	}

	// Reserves honour no-lapse guarantees (#214): a policy carrying the
	// basic guarantee pays the keep-in-force premium on this reprojection
	// (lapse_prevention::keep_in_force_premium) — the Minimum Monthly
	// Premium while the month is within the guarantee period, then the
	// premium that leaves the cash value at the lapse threshold + $0.01.
	// The latter is the engine's backward-walk solve (plain_cv_gap)
	// transcribed term for term, approximation included: the month's COI is
	// taken on the START-of-month amount at risk, the undiscounted death
	// benefit the state carries in (the prior row's, or the outer path's at
	// the valuation month) less the opening AV.
	if v := cfg.Reserve.Vm20; v != nil && v.KeepInForce {
		kifStyle, err := ps.styleFor(`$#,##0.00`, false)
		if err != nil {
			return err
		}
		rateName, loadName := "GuarRate", "GuarPremiumLoadPct"
		if v.ProjectionBasis == "current" {
			loadName = "PremiumLoadPct"
			if v.NgeTargetSpread != nil {
				rateName = "Vm20CreditedRate"
			} else {
				rateName = "CreditedRate"
			}
		}
		for m := 1; m <= months; m++ {
			dbBom := fmt.Sprintf("INDEX(%s!%s%d:%s%d,ValuationMonth)", SheetProjection,
				projCols["death_benefit"], projDataStart, projCols["death_benefit"], projDataStart+cfg.ProjectionMonths-1)
			if m > 1 {
				dbBom = projCell(cols, "death_benefit", m-1)
			}
			begAv, q := projCell(cols, "beg_av", m), projCell(cols, "coi_rate_m", m)
			i := fmt.Sprintf("((1+%s)^(1/12)-1)", rateName)
			a := fmt.Sprintf("(1-%s-%s)*(1+%s)", q, loadName, i)
			b := fmt.Sprintf("(%s+LoanBalance+0.01)-(%s-%s-%s-%s*MAX(%s-%s,0))*(1+%s)",
				projCell(cols, "surrender_charge", m), begAv,
				projCell(cols, "policy_fee", m), projCell(cols, "unit_load", m),
				q, dbBom, begAv, i)
			cvGap := fmt.Sprintf("IF(%s<=0,0,MAX(0,(%s)/(%s)))", a, b, a)
			cell := projCell(cols, "premium", m)
			if err := f.SetCellFormula(sheet, cell, fmt.Sprintf("=IF(%s<=BasicNlgMonths,MinimumMonthlyPremium,%s)",
				projCell(cols, "mo", m), cvGap)); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cell, cell, kifStyle); err != nil {
				return err
			}
		}
	}

	matBound := "(MaturityAge-IssueAge)*12"
	lockFlag, err := ps.styleFor(int0, false)
	if err != nil {
		return err
	}
	usd := `$#,##0.00`
	lockUsd, err := ps.styleFor(usd, false)
	if err != nil {
		return err
	}
	scalarRow := 5

	// VM-20 DR cash-flow columns (PR-4, T-231) — the CashFlowMethod walk on
	// the SAME reprojection AV/DB columns, under the vm20 basis's JOINT
	// decrement (prescribed mortality + the bundle's lapse — the composable
	// inner-loop path attaches the bundle lapse table, RAW rates: the §9
	// ×0.85 margin is not applied, base_rate ignores adjustments), at the
	// flat NAER. Flows per engine.rs cycle order: ApplyLapse FIRST
	// (surrender benefit = inforce_bom × lapse_m × max(BOM AV − SC_bom, 0)
	// @1194, then decrement), premium (pool) = premium × inforce-after-lapse
	// (@785), death_claims = inforce-after-lapse × q_m × DB (@1180,
	// ApplyMortality at cycle end). Benefits = death claims + surrender
	// benefits (dispatch @1446) + the maturity endowment on the period that
	// reaches maturity_age — never inside the 360-month cap on the golden,
	// so no column here; a run whose path reaches maturity needs one. Discount offset 0 at the FIRST future
	// month (the fixed CFM anchor; the pre-fix skip is the PR-4 engine
	// finding). Path break: BOM inforce < 1e-12 / AV < 0 / horizon.
	//
	// Projected company expense (spec/reserve-expenses) is booked at the
	// start of the month on the opening lives: a twelfth of the annual
	// per-policy amount, per-death and per-surrender amounts on the month's
	// expected deaths and surrenders of those lives, all inflated by the
	// engine's per-firing factor (a blue input — the scenario rate path is
	// not persisted), plus a rate on the premium paid. Each category's
	// margin is folded into the four Vm20Exp* inputs.
	if cfg.Reserve.Vm20 != nil {
		colAt := func(off int) string {
			s, _ := excelize.ColumnNumberToName(len(order) + off)
			return s
		}
		lapseCol, qmCol, survCol, liveCol := colAt(5), colAt(6), colAt(7), colAt(8)
		sbCol, premCol, dcCol, discCol, pvCol := colAt(9), colAt(10), colAt(11), colAt(12), colAt(13)
		matCol := colAt(14)
		inflCol, expCol := colAt(17), colAt(18)
		exp := cfg.Reserve.Vm20.Expense
		factors := cfg.Reserve.Vm20.ExpenseInflation()
		if exp.HasDollar() && len(factors) == 0 {
			return fmt.Errorf("gmf projection: the vm20 DR bundle books inflating expense but the run emitted no expense_inflation_{k} components — re-run the golden reserve config")
		}
		for col, h := range map[string]string{
			lapseCol: "lapse_m_vm20", qmCol: "q_m_vm20", survCol: "bom_inforce_vm20",
			liveCol: "live_vm20", sbCol: "surr_benefits_vm20", premCol: "premium_pool_vm20",
			dcCol: "death_claims_vm20", discCol: "disc_naer", pvCol: "pv_net_vm20",
			matCol: "maturity_vm20", inflCol: "expense_inflation (engine)", expCol: "expense_vm20",
		} {
			cell := fmt.Sprintf("%s%d", col, projHeaderRow)
			if err := f.SetCellStr(sheet, cell, h); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cell, cell, st.tableHeader); err != nil {
				return err
			}
		}
		rateFmt := "0.000000000"
		lockRate, err := ps.styleFor(rateFmt, false)
		if err != nil {
			return err
		}
		for m := 1; m <= months; m++ {
			row := projDataStart + m - 1
			mo := projCell(cols, "mo", m)
			begAv := projCell(cols, "beg_av", m)
			polYr := projCell(cols, "pol_yr", m)
			set := func(col, formula string, style int) error {
				cell := fmt.Sprintf("%s%d", col, row)
				if err := f.SetCellFormula(sheet, cell, formula); err != nil {
					return err
				}
				return f.SetCellStyle(sheet, cell, cell, style)
			}
			// Monthly decrements (constant-force conversions —
			// build_cycle_context_impl @323/@330); blank past maturity so
			// the lookups stay in range.
			guard := fmt.Sprintf("%s>%s", mo, matBound)
			if err := set(lapseCol, fmt.Sprintf("=IF(%s,\"\",1-(1-VLOOKUP(%s,VM20Lapse_Table,2,FALSE))^(1/12))",
				guard, polYr), lockRate); err != nil {
				return err
			}
			if err := set(qmCol, fmt.Sprintf("=IF(%s,\"\",1-(1-VLOOKUP(%s,VM20Mort_Table,2,FALSE))^(1/12))",
				guard, polYr), lockRate); err != nil {
				return err
			}
			// BOM inforce: 1 at the anchor; then × (1−lapse) × (1−q).
			surv := "=1"
			if m > 1 {
				surv = fmt.Sprintf("=IF(%s,\"\",%s%d*(1-%s%d)*(1-%s%d))",
					guard, survCol, row-1, lapseCol, row-1, qmCol, row-1)
			}
			if err := set(survCol, surv, lockRate); err != nil {
				return err
			}
			// Under keep-in-force a month may open negative while the
			// basic guarantee protects it (mo ≤ BasicNlgMonths) or in the
			// first month after, whose premium restores it; a negative value
			// later than that lapses with no value.
			cond := fmt.Sprintf("IF(AND(%s%d>=1E-12,%s>=0),1,0)", survCol, row, begAv)
			if cfg.Reserve.Vm20.KeepInForce {
				cond = fmt.Sprintf("IF(AND(%s%d>=1E-12,OR(%s>=0,%s<=BasicNlgMonths+1)),1,0)", survCol, row, begAv, mo)
			}
			bound := fmt.Sprintf("%s>MIN(%s,ValuationMonth+InnerHorizonMonths)", mo, matBound)
			var live string
			if m == 1 {
				live = fmt.Sprintf("=IF(%s,0,%s)", bound, cond)
			} else {
				live = fmt.Sprintf("=IF(OR(%s%d=0,%s),0,%s)", liveCol, row-1, bound, cond)
			}
			if err := set(liveCol, live, lockFlag); err != nil {
				return err
			}
			// ApplyLapse: SV on the BOM AV with the BOM-based charge (the
			// registry's own surrender_charge column).
			if err := set(sbCol, fmt.Sprintf("=IF(%s%d=1,%s%d*%s%d*MAX(%s-%s,0),\"\")",
				liveCol, row, survCol, row, lapseCol, row,
				begAv, projCell(cols, "surrender_charge", m)), lockUsd); err != nil {
				return err
			}
			afterLapse := fmt.Sprintf("%s%d*(1-%s%d)", survCol, row, lapseCol, row)
			if err := set(premCol, fmt.Sprintf("=IF(%s%d=1,%s*%s,\"\")",
				liveCol, row, afterLapse, projCell(cols, "premium", m)), lockUsd); err != nil {
				return err
			}
			if err := set(dcCol, fmt.Sprintf("=IF(%s%d=1,%s*%s%d*%s,\"\")",
				liveCol, row, afterLapse, qmCol, row, projCell(cols, "death_benefit", m)), lockUsd); err != nil {
				return err
			}
			if err := set(discCol, fmt.Sprintf("=(1+Naer)^(-(%s-ValuationMonth-1)/12)", mo), lockRate); err != nil {
				return err
			}
			// Maturity endowment on the cycle that reaches maturity_age
			// (engine.rs project_reprojected_path books AV·inforce − loan
			// after the month's decrements): the reprojection's per-contract
			// EOM AV × survivors after lapse and mortality. Live only when
			// the path reaches maturity inside the inner horizon.
			afterDecrements := fmt.Sprintf("%s*(1-%s%d)", afterLapse, qmCol, row)
			if err := set(matCol, fmt.Sprintf("=IF(AND(%s%d=1,%s=%s),MAX(%s-LoanBalance,0)*%s,\"\")",
				liveCol, row, mo, matBound, projCell(cols, "eom_av", m), afterDecrements), lockUsd); err != nil {
				return err
			}
			// The engine's factor for this calendar month of the walk; the
			// lookup holds the last one beyond the emitted series.
			factor := 1.0
			if len(factors) > 0 {
				factor = factors[min(m, len(factors))-1]
			}
			inflCell := fmt.Sprintf("%s%d", inflCol, row)
			if err := f.SetCellFloat(sheet, inflCell, factor, -1, 64); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, inflCell, inflCell, st.inputBlue); err != nil {
				return err
			}
			if err := set(expCol, fmt.Sprintf("=IF(%s%d=1,Vm20ExpPctPaidPremium*%s%d+%s%d*%s%d*(Vm20ExpPerPolicy/12+Vm20ExpPerDeath*%s%d+Vm20ExpPerSurrender*%s%d),\"\")",
				liveCol, row, premCol, row, inflCol, row, survCol, row, qmCol, row, lapseCol, row), lockUsd); err != nil {
				return err
			}
			if err := set(pvCol, fmt.Sprintf("=IF(%s%d=1,(%s%d+%s%d+N(%s%d)+%s%d-%s%d)*%s%d,\"\")",
				liveCol, row, dcCol, row, sbCol, row, matCol, row, expCol, row, premCol, row, discCol, row), lockUsd); err != nil {
				return err
			}
		}
		// DrProspective — SUM ignores the "" text on dead rows.
		drLabelCol, drValueCol := colAt(15), colAt(16)
		label := fmt.Sprintf("%s%d", drLabelCol, scalarRow+3)
		if err := f.SetCellStr(sheet, label,
			"DR prospective at v (= Σ (death claims + surrender benefits + maturity endowment + expense − premiums) × v^k at NAER — the CFM walk, compute_cash_flow_prospective)"); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, label, label, st.label); err != nil {
			return err
		}
		drCell := fmt.Sprintf("%s%d", drValueCol, scalarRow+3)
		if err := f.SetCellFormula(sheet, drCell, fmt.Sprintf("=SUM(%s%d:%s%d)",
			pvCol, projDataStart, pvCol, projDataStart+months-1)); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, drCell, drCell, lockUsd); err != nil {
			return err
		}
		if err := f.SetDefinedName(&excelize.DefinedName{
			Name: "DrProspective", RefersTo: fmt.Sprintf("'%s'!$%s$%d", sheet, drValueCol, scalarRow+3),
		}); err != nil {
			return err
		}
		// The DR bundle's expense, margin applied (config_reserve.go
		// vm20Expense) — blue assumption inputs.
		for i, in := range []struct {
			name, label string
			value       float64
		}{
			{"Vm20ExpPerPolicy", "Expense per policy, annual (× margin; inflates)", exp.PerPolicy},
			{"Vm20ExpPerDeath", "Expense per death (× margin; inflates)", exp.PerDeath},
			{"Vm20ExpPerSurrender", "Expense per surrender (× margin; inflates)", exp.PerSurrender},
			{"Vm20ExpPctPaidPremium", "Expense rate on premium paid (× margin)", exp.PctPaidPremium},
		} {
			r := scalarRow + 4 + i
			label := fmt.Sprintf("%s%d", drLabelCol, r)
			if err := f.SetCellStr(sheet, label, in.label); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, label, label, st.label); err != nil {
				return err
			}
			cell := fmt.Sprintf("%s%d", drValueCol, r)
			if err := f.SetCellFloat(sheet, cell, in.value, -1, 64); err != nil {
				return err
			}
			if err := f.SetCellStyle(sheet, cell, cell, st.inputBlue); err != nil {
				return err
			}
			if err := f.SetDefinedName(&excelize.DefinedName{
				Name: in.name, RefersTo: fmt.Sprintf("'%s'!$%s$%d", sheet, drValueCol, r),
			}); err != nil {
				return err
			}
		}
	}

	// Vm20SeedAV — the reprojection anchor: the OUTER path's per-contract
	// EOM AV at the valuation month (dispatch state.account_value; the same
	// value the CSV floor and r-ratio numerator read).
	labelCol, err := excelize.ColumnNumberToName(len(order) + 15)
	if err != nil {
		return err
	}
	valueCol, err := excelize.ColumnNumberToName(len(order) + 16)
	if err != nil {
		return err
	}
	seedLabel := fmt.Sprintf("%s%d", labelCol, scalarRow+2)
	if err := f.SetCellStr(sheet, seedLabel, "Seed AV (outer EOM AV at ValuationMonth)"); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, seedLabel, seedLabel, st.label); err != nil {
		return err
	}
	seedCell := fmt.Sprintf("%s%d", valueCol, scalarRow+2)
	if err := f.SetCellFormula(sheet, seedCell,
		fmt.Sprintf("=INDEX(%s!%s%d:%s%d,ValuationMonth)", SheetProjection,
			projCols["eom_av"], projDataStart, projCols["eom_av"], projDataStart+cfg.ProjectionMonths-1)); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, seedCell, seedCell, lockUsd); err != nil {
		return err
	}
	if err := f.SetDefinedName(&excelize.DefinedName{
		Name: "Vm20SeedAV", RefersTo: fmt.Sprintf("'%s'!$%s$%d", sheet, valueCol, scalarRow+2),
	}); err != nil {
		return err
	}
	if err := f.SetColWidth(sheet, labelCol, labelCol, 46); err != nil {
		return err
	}

	if err := f.SetPanes(sheet, &excelize.Panes{
		Freeze: true, XSplit: 3, YSplit: projHeaderRow,
		TopLeftCell: fmt.Sprintf("D%d", projDataStart), ActivePane: "bottomRight",
	}); err != nil {
		return err
	}
	return protectSignalOnly(f, sheet)
}

// buildReserveDemoSheet renders the DEC-205 single-month reserve
// demonstration (T-223 + T-230 + xxx-axxx T-431): every stage of the basic
// NSL chain at the ValuationMonth input, tied against the engine's emitted
// breakdown components — plus the Model Reg chain (with its live alt-min
// stack and the LIVE two-sided deficiency formula) when the run carries a
// model-reg basis. Rows are laid sequentially (the §8D shadow floor and
// the alt chain extend the fixed pre-xxx-axxx layout), with every
// cross-referenced cell reached through its captured address or defined
// name.
func buildReserveDemoSheet(f *excelize.File, st *styles, cfg *WorkbookConfig, projCols, guarCols map[string]string) error {
	sheet := SheetReserveDemo
	ri := cfg.Reserve
	n := cfg.SolveMonths()

	if err := f.SetCellStr(sheet, "A1",
		fmt.Sprintf("Reserve — UL-CRVM demonstration (basis %s) at the ValuationMonth input (Assumptions; default %d). "+
			"Move the month and every stage recomputes; the gate verifies at the default.", ri.BasisName, ri.ValuationMonth)); err != nil {
		return err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return err
	}

	// INDEX helpers: commutation index t = ValuationMonth ⇒ position VM+1
	// in the t = 0.. ranges; Projection month m ⇒ position m in the 1..
	// ranges.
	comm := func(col string) string {
		return fmt.Sprintf("INDEX('%s'!%s,ValuationMonth+1)", SheetCommutation, commRange(col, 0, n-1))
	}
	gmpComm := func(col string) string {
		return fmt.Sprintf("INDEX('%s'!%s,ValuationMonth+1)", SheetGmpCommutation, commRange(col, 0, n-1))
	}
	proj := func(qid string) string {
		return fmt.Sprintf("INDEX(%s!%s%d:%s%d,ValuationMonth)", SheetProjection,
			projCols[qid], projDataStart, projCols[qid], projDataStart+cfg.ProjectionMonths-1)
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

	// Header row for the derivation table.
	for col, h := range map[string]string{
		"A": "Stage (engine source in design §2)", "B": "Workbook formula",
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

	// ── Sequential row layer ────────────────────────────────────────────
	next := 4
	modelRegFrom := 4 // first Model Reg derivation row (set before layGate("…", "ModelRegGate"))
	var layErr error
	must := func(err error) {
		if layErr == nil {
			layErr = err
		}
	}
	// lay writes one derivation row and returns its B-cell address. An
	// engineComp ties columns C/D/E against comps; optional means the
	// engine omits the row when zero. A non-empty name registers a
	// workbook-level defined name on the B cell.
	lay := func(label, formula, engineComp string, comps map[string]float64, optional bool, name string) string {
		r := next
		next++
		must(f.SetCellStr(sheet, fmt.Sprintf("A%d", r), label))
		must(f.SetCellStyle(sheet, fmt.Sprintf("A%d", r), fmt.Sprintf("A%d", r), st.label))
		bc := fmt.Sprintf("B%d", r)
		must(f.SetCellFormula(sheet, bc, formula))
		must(f.SetCellStyle(sheet, bc, bc, lockUsd))
		if name != "" {
			must(f.SetDefinedName(&excelize.DefinedName{
				Name: name, RefersTo: fmt.Sprintf("%s!$B$%d", sheet, r),
			}))
		}
		if engineComp != "" {
			ev, ok := comps[engineComp]
			if !ok {
				if !optional {
					must(fmt.Errorf("reserve demo: engine component %q missing for basis %s at month %d",
						engineComp, ri.BasisName, ri.ValuationMonth))
				}
				ev = 0 // the engine omits zero rows (deficiency_addition)
			}
			cc := fmt.Sprintf("C%d", r)
			must(f.SetCellFloat(sheet, cc, ev, -1, 64))
			must(f.SetCellStyle(sheet, cc, cc, engineStyle))
			must(f.SetCellFormula(sheet, fmt.Sprintf("D%d", r), fmt.Sprintf("=ABS(B%d-C%d)", r, r)))
			must(f.SetCellFormula(sheet, fmt.Sprintf("E%d", r),
				fmt.Sprintf(`=IF(D%d<=Tolerance,"PASS","FAIL")`, r)))
		}
		return bc
	}
	// layValue writes a live-vs-engine tie row where the engine side is a
	// scalar value rather than a breakdown component.
	layValue := func(label, formula string, engine float64) {
		r := next
		next++
		must(f.SetCellStr(sheet, fmt.Sprintf("A%d", r), label))
		must(f.SetCellFormula(sheet, fmt.Sprintf("B%d", r), formula))
		must(f.SetCellStyle(sheet, fmt.Sprintf("B%d", r), fmt.Sprintf("B%d", r), lockUsd))
		must(f.SetCellFloat(sheet, fmt.Sprintf("C%d", r), engine, -1, 64))
		must(f.SetCellStyle(sheet, fmt.Sprintf("C%d", r), fmt.Sprintf("C%d", r), engineStyle))
		must(f.SetCellFormula(sheet, fmt.Sprintf("D%d", r), fmt.Sprintf("=ABS(B%d-C%d)", r, r)))
		must(f.SetCellFormula(sheet, fmt.Sprintf("E%d", r),
			fmt.Sprintf(`=IF(D%d<=Tolerance,"PASS","FAIL")`, r)))
	}
	// layInvariant writes a |residual| ≤ Tolerance verdict row on a
	// defined name.
	layInvariant := func(label, name string) {
		r := next
		next++
		must(f.SetCellStr(sheet, fmt.Sprintf("A%d", r), label))
		must(f.SetCellFormula(sheet, fmt.Sprintf("B%d", r), "="+name))
		must(f.SetCellFormula(sheet, fmt.Sprintf("E%d", r),
			fmt.Sprintf(`=IF(ABS(%s)<=Tolerance,"PASS","FAIL")`, name)))
	}
	// layGate writes a section-gate row over the D/E rows [from, next).
	layGate := func(label, name string) {
		from := 4
		if name == "ModelRegGate" {
			from = modelRegFrom
		}
		last := next - 1
		r := next
		next++
		must(f.SetCellStr(sheet, fmt.Sprintf("A%d", r), label))
		must(f.SetCellStyle(sheet, fmt.Sprintf("A%d", r), fmt.Sprintf("A%d", r), st.tableHeader))
		// ISERROR(SUM(D...)) propagates any error cell in the block into a
		// hard FAIL — COUNTIF alone would skip error cells and silently
		// pass (the DEC-305 fail-loud convention, retained even though the
		// live deficiency formula no longer produces #N/A by design).
		must(f.SetCellFormula(sheet, fmt.Sprintf("E%d", r),
			fmt.Sprintf(`=IF(ISERROR(SUM(D%d:D%d)),"FAIL",IF(COUNTIF(E%d:E%d,"FAIL")=0,"PASS","FAIL"))`,
				from, last, from, last)))
		must(f.SetDefinedName(&excelize.DefinedName{
			Name: name, RefersTo: fmt.Sprintf("%s!$E$%d", sheet, r),
		}))
	}

	// The AG38 §8D ShadowAccountFunded floor: per-contract EOM AV on the
	// AtEvent{month 1} path at the valuation month (index MAX(1, ValuationMonth),
	// floored at 0; matches dispatch.rs ShadowAccountFunded).
	shadowFloorFormula := fmt.Sprintf("=MAX(0,INDEX('%s'!%s%d:%s%d,MAX(1,ValuationMonth)))",
		SheetGuarProjection,
		guarCols["eom_av"], projDataStart, guarCols["eom_av"], projDataStart+n-1)
	shadowFloorLabel := "Floor 3 — ShadowAccountFunded (= AtEvent{month 1} per-contract EOM AV at ValuationMonth, floored at 0)"

	// pv_future_beta_at_v: the engine's own v<12 / v≥12 branch.
	pvBeta := fmt.Sprintf(
		"=IF(ValuationMonth<12,"+
			"CrvmBetaInput*'%[1]s'!%[2]s*('%[1]s'!%[3]s/%[4]s)*('%[1]s'!%[5]s/%[6]s),"+
			"CrvmBetaInput*%[7]s)",
		SheetCommutation,
		commCell("annuity_wl", 12), commCell("l", 12), comm("l"),
		commCell("disc", 12), comm("disc"),
		comm("annuity_wl"))

	// ── Basic chain ─────────────────────────────────────────────────────
	ec := ri.EngineComponents
	pvDbB := lay("PV at v of future benefits (= (Σ≥v Cx·DB + EndowPv) / (l[v]·disc[v]) — the pure endowment is always ahead of v)",
		fmt.Sprintf("=(%s+CrvmEndowPv)/(%s*%s)", comm("revcxdb"), comm("l"), comm("disc")), "", ec, false, "")
	pvBetaB := lay("PV at v of future Beta receipts (v<12: from month 12; v≥12: annuity from v)",
		pvBeta, "", ec, false, "")
	prospB := lay("Prospective reserve at v",
		fmt.Sprintf("=%s-%s", pvDbB, pvBetaB), "prospective_reserve", ec, false, "ReserveProspective")
	fundB := lay("Current fund (= the outer EOM AV at v — dispatch state.account_value; the r numerator and the CSV floor's AV)",
		"="+proj("eom_av"), "", ec, false, "")
	// The hybrid at-issue construct carries no r-ratio and no deficiency
	// (ul_crvm_no_deficiency); the flexible-UL r-ratio on the GMP track and
	// the alt-min overlay are the Model Reg chain's, below.
	rB := lay("Adequacy ratio r (= 1 — unity on this construct; the flexible-UL r-ratio is the Model Reg chain's)",
		"=1", "adequacy_ratio", ec, false, "")
	crvmB := lay("CRVM reserve (= prospective × r)",
		fmt.Sprintf("=%s*%s", prospB, rB), "crvm_reserve", ec, false, "ReserveCrvm")
	floors := []string{
		lay("Floor 0 — Zero", "=0", "floor_0", ec, false, ""),
		lay("Floor 1 — CSV (= AV(v) × (1 − SC rate at year ⌊v/12⌋+1); the floor's own lookup — dispatch @758 — on the VALUATION state's EOM AV, distinct from the projection's BOM-based charge; loan not netted)",
			fmt.Sprintf("=%s-VLOOKUP(INT(ValuationMonth/12)+1,SC_Sched,2,FALSE)*MAX(%s,0)", fundB, fundB),
			"floor_1", ec, false, ""),
	}
	lay("NSL (= max(CRVM, floors); no offsets)",
		fmt.Sprintf("=MAX(%s,%s)", crvmB, strings.Join(floors, ",")), "nsl", ec, false, "ReserveNsl")

	next++ // spacer
	layValue("Alpha — workbook vs engine", "=CrvmAlpha", ri.EngineAlpha)
	layValue("Beta (closed form) — workbook vs engine", "=CrvmBetaClosed", ri.EngineBeta)
	// Terminal convergence (reserve-horizon-grading FR-5): at the last firing
	// before maturity the reported reserve equals the terminal value V_T —
	// the per-contract EOM AV at month T−1, gross of loan
	// (reserve_grading::terminal_value; the CashSurrenderValue floor is what
	// delivers it). Rendered only when the run reached that firing.
	if ri.TerminalNsl != nil {
		layValue("Terminal value V_T — per-contract EOM AV at month T−1 (gross of loan; reserve_grading::terminal_value) vs the engine's reported reserve (nsl) at that last firing",
			fmt.Sprintf("=INDEX(%s!%s%d:%s%d,(MaturityAge-IssueAge)*12-1)", SheetProjection,
				projCols["eom_av"], projDataStart, projCols["eom_av"], projDataStart+cfg.ProjectionMonths-1),
			*ri.TerminalNsl)
	}
	layValue("Expense allowance E — workbook vs engine", "=CrvmExpAllow", ri.EngineExpAllowance)
	layInvariant("At-issue zero-reserve invariant at the engine Beta (|residual| ≤ Tolerance)",
		"CrvmInvariantResidual")
	next++ // spacer
	layGate("RESERVE GATE (all rows above)", "ReserveGate")

	// ── Model Reg chain (xxx-axxx T-431) ────────────────────────────────
	// The GMP/GMF construct beside the basic chain — with the alt-min
	// stack LIVE (AltMinGMP sheets) and the DEC-305 NA() trap RETIRED:
	// the deficiency row is the two-sided formula, verified in BOTH
	// states (closed golden ties 0; the ULSG firing golden ties the
	// positive addition).
	if mr := ri.ModelReg; mr != nil {
		next++ // spacer
		hdr := next
		next++
		if err := f.SetCellStr(sheet, fmt.Sprintf("A%d", hdr),
			fmt.Sprintf("Model Reg 585 chain (method %s, basis %s) — GMP-funded track, GMF(v) at the valuation month, GMP deficiency gate LIVE in both states (DEC-301..305, xxx-axxx)",
				mr.MethodName, mr.BasisName)); err != nil {
			return err
		}
		if err := f.SetCellStyle(sheet, fmt.Sprintf("A%d", hdr), fmt.Sprintf("A%d", hdr), st.tableHeader); err != nil {
			return err
		}
		modelRegFrom = next
		mc := mr.Components
		lay("GMP — level modal (blue input on Assumptions; RAW f64, never rounded — the precision ruling)",
			"=GmpModal", "guaranteed_maturity_premium_modal", mc, false, "")
		lay("GMP annualized (= modal × mode; the gate compares /12 vs Beta)",
			"=GmpAnnualized", "guaranteed_maturity_premium_annualized", mc, false, "")
		mrGmfB := lay("GMF(v) — the GMP track's per-contract EOM AV AT the valuation month (GMP-Projection; NOT the terminal read)",
			"=GmpTrackGmfAtV", "guaranteed_maturity_fund", mc, false, "ModelRegGmf")
		mrRB := lay("Adequacy ratio r (= 0 if fund ≤ 0; else min(1, fund/GMF(v)) — GMF ≤ 0 is a HARD ENGINE ERROR on this construct, no r = 1 arm)",
			fmt.Sprintf("=IF(%s<=0,0,MIN(1,%s/%s))", fundB, fundB, mrGmfB), "adequacy_ratio", mc, false, "")
		mrProspB := lay("Prospective reserve at v (GMP-Commutation stack — DB from the GMP-funded track, DEC-304)",
			"=GmpProspective", "prospective_reserve", mc, false, "")
		lay("CRVM reserve (= prospective × r)",
			fmt.Sprintf("=%s*%s", mrProspB, mrRB), "crvm_reserve", mc, false, "ModelRegCrvm")
		lay("Alpha (GMP stack — equals the basic stack's when the corridor never binds; proven live)",
			"=GmpAlpha", "alpha", mc, false, "")
		lay("Beta (GMP stack, closed form — the gate's valuation net premium)",
			"=GmpBetaClosed", "beta", mc, false, "")
		// The pure endowment the GMP track carries by construction (it
		// endows for the specified amount at maturity): l[n]·vⁿ·M, emitted
		// as pv_maturity_benefit. Exactly 0 at the limiting age (every
		// maturity-121 golden) and live on the maturity goldens. Optional:
		// runs before the component existed omit it.
		lay("Pure endowment PV at issue (GMP track; = l[n]·vⁿ·M — EndowPv; commutation.rs pv_maturity_benefit_at_issue)",
			"=GmpEndowPv", "pv_maturity_benefit", mc, true, "")
		lay("Expense allowance E (GMP stack)",
			"=GmpExpAllow", "expense_allowance", mc, false, "")
		// The alt-min chain, live (REQ-420 emission; REQ-304 recursion).
		lay("Alt-min GMP — modal (blue input on Assumptions; the REQ-304 alt-basis re-solve; = GMP on table-COI products)",
			"=AltMinGmpModal", "alt_min_gmp_modal", mc, false, "")
		lay("Alt-min GMP annualized (= alt modal × mode)",
			"=AltMinGmpAnnualized", "alt_min_gmp_annualized", mc, false, "")
		mrAltGmfB := lay("GMF_alt(v) — the ALT GMP track's per-contract EOM AV at the valuation month (AltMinGMP-Projection)",
			"=AltGmpTrackGmfAtV", "alt_min_guaranteed_maturity_fund", mc, false, "ModelRegGmfAlt")
		mrAltRB := lay("Alt-min r (same rule on GMF_alt(v))",
			fmt.Sprintf("=IF(%s<=0,0,MIN(1,%s/%s))", fundB, fundB, mrAltGmfB), "alt_min_adequacy_ratio", mc, false, "")
		mrAltProspB := lay("Alt-min prospective at v (AltMinGMP-Commutation stack — alt mortality/discount, DB from the ALT track)",
			"=AltGmpProspective", "alt_min_prospective_reserve", mc, false, "")
		lay("Alt-min CRVM (= alt prospective × alt r) — the `alt` side of the deficiency addition",
			fmt.Sprintf("=%s*%s", mrAltProspB, mrAltRB), "alt_min_crvm_reserve", mc, false, "AltMinGmpCrvm")
		mrDefB := lay("Deficiency (DEC-303 GMP gate, LIVE both ways — xxx-axxx retired the DEC-305 #N/A trap: 0 when GmpAnnualized/12 ≥ Beta, else max(0, alt-min CRVM − CRVM); state-INDEPENDENT — the ULSG golden ties the FIRED value, the closed goldens tie 0)",
			"=IF(GmpAnnualized/12>=GmpBetaClosed,0,MAX(0,AltMinGmpCrvm-ModelRegCrvm))",
			"deficiency_addition", mc, true, "")
		mrSubB := lay("Subtotal (= CRVM + deficiency)",
			fmt.Sprintf("=ModelRegCrvm+%s", mrDefB), "", mc, false, "")
		mrFloors := []string{
			lay("Floor 0 — Zero", "=0", "floor_0", mc, false, ""),
			lay("Floor 1 — CSV (identical computation to the basic chain's CSV floor — same policy state)",
				fmt.Sprintf("=%s-VLOOKUP(INT(ValuationMonth/12)+1,SC_Sched,2,FALSE)*MAX(%s,0)", fundB, fundB),
				"floor_1", mc, false, ""),
			lay("Floor 2 — TabularCost on the GMP commutation (= factor × Cx[v] × SpecifiedAmount / l[v])",
				fmt.Sprintf("=TabularFactor*%s*SpecifiedAmount/%s", gmpComm("cx"), gmpComm("l")),
				"floor_2", mc, false, ""),
		}
		if mr.ShadowFloorPath != "" {
			mrFloors = append(mrFloors, lay(shadowFloorLabel, shadowFloorFormula, "floor_3", mc, false, ""))
		}
		lay("NSL (= max(subtotal, floors); no offsets)",
			fmt.Sprintf("=MAX(%s,%s)", mrSubB, strings.Join(mrFloors, ",")), "nsl", mc, false, "ModelRegNsl")
		layInvariant("GMP-stack at-issue invariant at the closed-form Beta (formula consistency — REQ-321)",
			"GmpInvariantResidual")
		layInvariant("AltMinGMP-stack at-issue invariant at the closed-form Beta (formula consistency)",
			"AltGmpInvariantResidual")
		layGate("MODEL REG GATE (all Model Reg rows)", "ModelRegGate")
	}
	if layErr != nil {
		return layErr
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
	cfRange := fmt.Sprintf("E4:E%d", next-1)
	if err := f.SetConditionalFormat(sheet, cfRange, []excelize.ConditionalFormatOptions{
		{Type: "cell", Criteria: "equal to", Value: `"FAIL"`, Format: &failFmt},
		{Type: "cell", Criteria: "equal to", Value: `"PASS"`, Format: &passFmt},
	}); err != nil {
		return err
	}

	for _, w := range []struct {
		col   string
		width float64
	}{{"A", 78}, {"B", 16}, {"C", 16}, {"D", 12}, {"E", 9}} {
		if err := f.SetColWidth(sheet, w.col, w.col, w.width); err != nil {
			return err
		}
	}
	return protectSignalOnly(f, sheet)
}
