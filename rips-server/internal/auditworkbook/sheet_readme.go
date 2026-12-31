package auditworkbook

// sheet_readme.go — T-022: the first sheet a reviewer sees. Purpose,
// faithfulness statement (verbatim per REQ), color legend, provenance block
// (commit / run / policy / timestamp / trace-capture line — REQ-023), and the
// tie-out summary. Fully locked.

import (
	"fmt"

	"github.com/xuri/excelize/v2"
)

// faithfulnessStatement is pinned verbatim by T-022: the workbook's formulas
// are a curated transcription of engine source, not an engine-emitted
// manifest — the tie-out gate is what carries the fidelity claim.
const faithfulnessStatement = "Faithfulness: every Projection formula is a curated transcription of the RIPS engine source " +
	"(each registry entry carries a source reference into the engine code), verified per quantity and per month " +
	"against engine-emitted output on the Tie-Out sheet. This is one notch weaker than an engine-declared manifest: " +
	"the engine does not emit its own formulas, so transcription fidelity rests on the tie-out gate, not on the engine."

func buildReadmeSheet(f *excelize.File, st *styles, cfg *WorkbookConfig, prov Provenance) error {
	sheet := SheetReadme
	type line struct {
		text  string
		style int
	}
	lines := []line{
		{"RIPS Audit Workbook", st.title},
		{fmt.Sprintf("Product %s — policy %s (%s/%s, issue age %d, specified amount $%.0f, DB option %s)",
			cfg.ProductKey, prov.PolicyID, cfg.Gender, cfg.RiskClass, cfg.IssueAge, cfg.SpecifiedAmount, cfg.DbOption), st.label},
		{"", 0},
		{"Purpose: an offline, RIPS-independent reconstruction of this policy's monthly account-value", st.label},
		{"mechanics on live Excel formulas. Change a blue input on the Assumptions sheet and the", st.label},
		{"Projection recomputes with no RIPS component running.", st.label},
		{"", 0},
		{faithfulnessStatement, st.label},
		{"", 0},
		{"Color legend:", st.tableHeader},
		{"  Blue, unlocked — input (Assumptions scalars/tables; Tie-Out engine values)", st.label},
		{"  Blue on yellow — primary what-if levers (face, credited rate, tolerance)", st.label},
		{"  Black, locked — live formula (Projection) or cross-sheet link (Tie-Out, green)", st.label},
		{"  Green / red fill — Tie-Out PASS / FAIL", st.label},
		{"", 0},
		{"Provenance:", st.tableHeader},
		{fmt.Sprintf("  RIPS engine commit: %s", prov.Commit), st.label},
		{fmt.Sprintf("  Run ID: %s", prov.RunID), st.label},
		{fmt.Sprintf("  Policy ID: %s", prov.PolicyID), st.label},
		{fmt.Sprintf("  Generated: %s", prov.Generated.UTC().Format("2006-01-02 15:04:05 UTC")), st.label},
		{"  Calculation trace captured: YES", st.label},
		{"", 0},
		{"Tie-out summary: see the Tie-Out sheet gate cell (TieOutGate). The headless recalc +", st.label},
		{"tie-out gate (PR-4) verifies it before the artifact ships; this cell also recomputes live.", st.label},
	}
	if cfg.Reserve != nil {
		lines = append(lines,
			line{"", 0},
			line{"UL-CRVM reserve demonstration (Reserve + Commutation + Guar-Projection sheets):", st.tableHeader},
			line{"  The Commutation sheet derives the CRVM valuation net premiums (Alpha/Beta) and the expense", st.label},
			line{"  allowance on live formulas from the hybrid guaranteed at-issue projection; the at-issue", st.label},
			line{"  zero-reserve invariant cell (CrvmInvariantResidual) is ~0 at the engine's solved Beta. The", st.label},
			line{"  Reserve sheet's basic chain derives that construct's NSL (prospective, unity r, the Zero/CSV", st.label},
			line{"  floors) at the ValuationMonth input (Assumptions); move the month and every stage recomputes.", st.label},
			line{"  The flexible-UL r-ratio, alt-min deficiency and TabularCost floor are the Model Reg chain's.", st.label},
			line{"  To reproduce the Beta solve yourself:", st.label},
			line{"  Data > What-If Analysis > Goal Seek — set cell BetaSolveResidual (Commutation sheet, Q16) to 0", st.label},
			line{"  by changing CrvmBetaInput (Q13). The result should match the engine's Beta within tolerance.", st.label},
		)
		if mr := cfg.Reserve.ModelReg; mr != nil {
			gateState := "CLOSED on this golden (GMP/12 ≥ Beta ⇒ deficiency 0)"
			if mr.GateFired() {
				gateState = "FIRED on this golden (GMP/12 < Beta ⇒ the addition ties live)"
			}
			lines = append(lines,
				line{"", 0},
				line{"Model Reg 585 leg (GMP-Projection + GMP-Commutation + AltMinGMP-Projection +", st.tableHeader},
				line{"AltMinGMP-Commutation sheets; Reserve sheet Model Reg rows):", st.tableHeader},
				line{"  The GMP-Projection track is the Model Reg GMP-funded at-issue path (opens at zero AV; the", st.label},
				line{"  modal GMP collected in-cycle; GUARANTEED-basis COI via GuarCOI_Table — the xxx-axxx ULSG", st.label},
				line{"  product prices its guarantees on a separate manual). GMF(v) is read AT the ValuationMonth.", st.label},
				line{"  The AltMinGMP sheets are the REQ-304 alt-min recursion rendered live: its own GMP input", st.label},
				line{"  (AltMinGmpModal), its own track, and its commutation on the alt-min mortality/discount.", st.label},
				line{"  The deficiency row is the LIVE two-sided DEC-303 gate — 0 when GmpAnnualized/12 ≥ Beta,", st.label},
				line{"  else max(0, alt-min CRVM − CRVM); the xxx-axxx feature retired the former #N/A trap, so", st.label},
				line{"  BOTH states verify in one artifact. Gate state: " + gateState + ".", st.label},
			)
		}
		if cfg.Reserve.Vm20 != nil {
			lines = append(lines,
				line{"", 0},
				line{"VM-20 leg (VM20 + NPR-Commutation + VM20-Projection sheets):", st.tableHeader},
				line{"  NPR-Commutation is the prescribed-basis stack (E = 0). The VM20 sheet derives NPR, the", st.label},
				line{"  cash-flow-method DR (its PV walk lives on VM20-Projection: joint mortality + lapse decrement,", st.label},
				line{"  surrender benefits + death claims + expense - premiums at the flat NAER; a guaranteed", st.label},
				line{"  policy pays the keep-in-force premium: the MMP through the guarantee period, then the", st.label},
				line{"  premium that keeps the cash value just above zero),", st.label},
				line{"  the SR CTE calculator over the per-scenario scenario reserves (blue engine inputs: starting", st.label},
				line{"  assets + GPVAD on the block's aggregate cash flow, VM-20 s5.B - recipe-path-gpvad; per-policy", st.label},
				line{"  NSLs on a run that opted out), and the reported", st.label},
				line{"  max(NPR, DR, SR) - each tied to the engine's emitted components at the ValuationMonth.", st.label},
			)
		}
	}
	if cfg.Solve != nil {
		lines = append(lines,
			line{"", 0},
			line{"Endowment premium solve (Solve + Solve-Projection sheets):", st.tableHeader},
			line{"  The Solve sheet verifies the engine's solved endowment premium by evaluating the residual", st.label},
			line{"  CSV(T) − DB(T) on live formulas at maturity month T — no iteration needed to validate a solve.", st.label},
			line{"  To reproduce the solve yourself: Data > What-If Analysis > Goal Seek — set cell ResidualCell", st.label},
			line{"  (Solve sheet, B12) to 0 by changing SolvePremium (Assumptions sheet). The result should match", st.label},
			line{"  SolvedPremium within tolerance. Works in Excel and LibreOffice; the artifact never depends on it.", st.label},
		)
	}
	for i, l := range lines {
		if l.text == "" {
			continue
		}
		cell := fmt.Sprintf("A%d", i+1)
		if err := f.SetCellStr(sheet, cell, l.text); err != nil {
			return err
		}
		if l.style != 0 {
			if err := f.SetCellStyle(sheet, cell, cell, l.style); err != nil {
				return err
			}
		}
	}
	if err := f.SetColWidth(sheet, "A", "A", 110); err != nil {
		return err
	}
	return protectSignalOnly(f, sheet)
}
