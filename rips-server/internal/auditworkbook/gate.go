package auditworkbook

// gate.go — PR-4: the tie-out gate (T-030..T-033). The gate is what upgrades
// the workbook from "plausible transcription" to "verified artifact":
//
//   1. Coverage (T-032): every tie-out quantity must map to an engine column
//      the readers actually emitted — a registry entry with no engine
//      counterpart is a hard failure, not a silent skip.
//   2. Independent recalc (T-030): headless LibreOffice recomputes every
//      formula in the saved xlsx — a real spreadsheet engine, independent of
//      excelize, near-Excel semantics. Any Excel error value in a Projection
//      or Tie-Out cell fails the gate with the cell address.
//   3. Per-quantity per-period diff (T-031): the recalculated formula values
//      are compared against the engine-emitted values, |formula − engine| ≤
//      tolerance, every tie-out period (or the T-033 --sampled subset).

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/xuri/excelize/v2"
)

// FindSoffice locates the LibreOffice binary: $PATH first, then the standard
// macOS app-bundle location. Empty string when not installed.
func FindSoffice() string {
	if p, err := exec.LookPath("soffice"); err == nil {
		return p
	}
	mac := "/Applications/LibreOffice.app/Contents/MacOS/soffice"
	if _, err := os.Stat(mac); err == nil {
		return mac
	}
	return ""
}

// sofficeRecalcTimeout bounds each headless LibreOffice conversion so a wedged
// soffice subprocess cannot hang the audit-workbook tie-out gate indefinitely.
// Package-level var so unit tests can exercise timeout handling quickly.
var sofficeRecalcTimeout = 2 * time.Minute

// RecalcWorkbook runs a headless LibreOffice convert on the workbook, which
// evaluates every formula and writes the computed results as cached values.
// Returns the path of the recalculated copy (same basename, in outDir).
func RecalcWorkbook(soffice, workbookPath, outDir string) (string, error) {
	if soffice == "" {
		return "", fmt.Errorf("LibreOffice (soffice) not found — install it or pass an explicit path")
	}
	abs, err := filepath.Abs(workbookPath)
	if err != nil {
		return "", err
	}
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		return "", fmt.Errorf("create recalc output dir: %w", err)
	}
	// Create an isolated per-invocation LibreOffice profile inside outDir and
	// remove it on return so /tmp/rips-lo-profile-* directories are never leaked.
	profile, err := os.MkdirTemp(outDir, ".lo-profile-*")
	if err != nil {
		return "", fmt.Errorf("create LibreOffice profile dir: %w", err)
	}
	defer func() { _ = os.RemoveAll(profile) }()

	args := []string{
		"-env:UserInstallation=file://" + profile,
		"--headless", "--convert-to", "xlsx", "--outdir", outDir, abs,
	}
	env := append(os.Environ(), "HOME="+outDir)

	runOnce := func() ([]byte, error) {
		ctx, cancel := context.WithTimeout(context.Background(), sofficeRecalcTimeout)
		defer cancel()
		cmd := exec.CommandContext(ctx, soffice, args...)
		cmd.Env = env
		configureSofficeTimeoutKill(cmd)
		out, runErr := cmd.CombinedOutput()
		if ctx.Err() == context.DeadlineExceeded {
			return out, fmt.Errorf("soffice timed out after %v: %w", sofficeRecalcTimeout, ctx.Err())
		}
		return out, runErr
	}

	out, err := runOnce()
	// Exit 81 is LibreOffice's "first run: user profile created, restart me"
	// — a fresh -env:UserInstallation bootstraps the profile and exits without
	// converting. One re-run with the same profile completes the conversion;
	// anything else is a real failure.
	if exitErr, ok := err.(*exec.ExitError); ok && exitErr.ExitCode() == 81 {
		out, err = runOnce()
	}
	if err != nil {
		return "", fmt.Errorf("headless recalc: %w\n%s", err, out)
	}
	converted := filepath.Join(outDir, filepath.Base(abs))
	if _, err := os.Stat(converted); err != nil {
		return "", fmt.Errorf("headless recalc produced no output at %s\n%s", converted, out)
	}
	return converted, nil
}

// CellError is one Excel error value found after recalc.
type CellError struct {
	Sheet, Cell, Value string
}

var excelErrorValues = []string{"#VALUE!", "#REF!", "#N/A", "#NAME?", "#DIV/0!", "#NULL!", "#NUM!"}

// ScanErrorCells returns every Excel error value in the given sheets of a
// recalculated workbook (T-030).
func ScanErrorCells(f *excelize.File, sheets []string) ([]CellError, error) {
	var errs []CellError
	for _, sheet := range sheets {
		rows, err := f.GetRows(sheet)
		if err != nil {
			return nil, fmt.Errorf("scan %s: %w", sheet, err)
		}
		for ri, row := range rows {
			for ci, v := range row {
				for _, ev := range excelErrorValues {
					if v == ev {
						addr, _ := excelize.CoordinatesToCellName(ci+1, ri+1)
						errs = append(errs, CellError{Sheet: sheet, Cell: addr, Value: v})
					}
				}
			}
		}
	}
	return errs, nil
}

// GateFailure is one per-quantity per-period tie-out miss (T-031).
type GateFailure struct {
	QID       string
	Month     int
	Formula   float64
	Engine    float64
	Tolerance float64
}

// GateReport is the gate's structured result. Pass() is the ship decision.
type GateReport struct {
	Months       []int    // periods the diff ran over
	MissingCols  []string // T-032 coverage gaps (hard failure)
	ErrorCells   []CellError
	Failures     []GateFailure
	RecalcedPath string
	// Solve carries the solve-phase results (workbook-solve-for T-132);
	// nil on runs without solve inputs.
	Solve *SolveGate
	// Reserve carries the reserve-phase results
	// (workbook-reserve-validation T-224); nil on runs without reserve
	// inputs.
	Reserve *ReserveGatePhase
}

// premiumTolerance is DEC-105: |workbook re-solve − engine| ≤ $0.02 (one
// bisection step each way).
const premiumTolerance = 0.02

// SolveGate is the solve phase of the gate: Layer-1 verification (residual
// at the engine premium + two-pass minimality, both through the independent
// LibreOffice recalc) and the Layer-2 Go re-solve compared against the
// engine within DEC-105.
type SolveGate struct {
	EnginePremium    float64
	ResidualAtEngine float64 // LibreOffice-recalced ResidualCell at SolvePremium = engine premium
	ResidualTol      float64
	ResidualPass     bool // ResidualAtEngine ≥ −ResidualTol
	ResidualAtPMinus float64
	MinimalityPass   bool // ResidualAtPMinus < 0 (one cent below the engine premium fails)
	ResolvedPremium  float64
	ResolveResult    SolveResult
	ResolvedResidual float64 // LibreOffice-recalced residual at the resolved premium
	PremiumDelta     float64 // |ResolvedPremium − EnginePremium|
	PremiumPass      bool    // PremiumDelta ≤ premiumTolerance
}

// Pass reports whether the solve phase allows the artifact to ship.
func (s *SolveGate) Pass() bool {
	return s.ResidualPass && s.MinimalityPass && s.PremiumPass
}

// Pass reports whether the artifact may ship.
func (r *GateReport) Pass() bool {
	if r.Solve != nil && !r.Solve.Pass() {
		return false
	}
	if r.Reserve != nil && !r.Reserve.Pass() {
		return false
	}
	return len(r.MissingCols) == 0 && len(r.ErrorCells) == 0 && len(r.Failures) == 0
}

// String renders the structured failure report (empty-string on pass).
func (r *GateReport) String() string {
	if r.Pass() {
		s := fmt.Sprintf("TIE-OUT GATE PASS (%d periods verified)", len(r.Months))
		if r.Solve != nil {
			s += fmt.Sprintf("\nSOLVE GATE PASS (residual %.4f at engine premium %.2f; minimality %.2f at −$0.01; re-solve %.2f, |Δ| = %.4f)",
				r.Solve.ResidualAtEngine, r.Solve.EnginePremium,
				r.Solve.ResidualAtPMinus, r.Solve.ResolvedPremium, r.Solve.PremiumDelta)
		}
		if r.Reserve != nil {
			s += fmt.Sprintf("\nRESERVE GATE PASS (invariant %.6f at engine Beta %.4f; sheet gate %s; Beta re-solve %.4f, |Δ| = %.4f)",
				r.Reserve.InvariantResidual, r.Reserve.EngineBeta,
				r.Reserve.SheetGate, r.Reserve.ResolvedBeta, r.Reserve.BetaDelta)
			if r.Reserve.Vm20Gate != "" {
				s += fmt.Sprintf("\nVM20 GATE PASS (sheet gate %s)", r.Reserve.Vm20Gate)
			}
			if r.Reserve.ModelRegGate != "" {
				s += fmt.Sprintf("\nMODEL REG GATE PASS (sheet gate %s; GMP residual %.4f at engine %.10f; minimality %.2f at −$0.01; NoSnap re-solve %.10f, rel Δ = %.2e)",
					r.Reserve.ModelRegGate, r.Reserve.GmpResidualAtEngine, r.Reserve.GmpEngine,
					r.Reserve.GmpResidualAtPMinus, r.Reserve.GmpResolved, r.Reserve.GmpRelDelta)
				if r.Reserve.AltGateFired {
					s += fmt.Sprintf("\nALT-GMP GATE PASS — FIRED deficiency verified (alt residual %.4f at engine %.10f; minimality %.2f at −$0.01; NoSnap re-solve %.10f, rel Δ = %.2e)",
						r.Reserve.AltGmpResidualAtEngine, r.Reserve.AltGmpEngine,
						r.Reserve.AltGmpResidualAtPMinus, r.Reserve.AltGmpResolved, r.Reserve.AltGmpRelDelta)
				}
			}
		}
		return s
	}
	var b strings.Builder
	b.WriteString("TIE-OUT GATE FAIL\n")
	for _, m := range r.MissingCols {
		fmt.Fprintf(&b, "  coverage: registry tie-out quantity has no emitted engine column: %s\n", m)
	}
	for _, e := range r.ErrorCells {
		fmt.Fprintf(&b, "  error cell: %s!%s = %s\n", e.Sheet, e.Cell, e.Value)
	}
	for _, f := range r.Failures {
		fmt.Fprintf(&b, "  diff: %s month %d: formula %.6f vs engine %.6f (|Δ| > %g)\n",
			f.QID, f.Month, f.Formula, f.Engine, f.Tolerance)
	}
	if s := r.Solve; s != nil {
		if !s.ResidualPass {
			fmt.Fprintf(&b, "  solve residual: %.4f at engine premium %.2f, want ≥ −%.2f (DEC-105)\n",
				s.ResidualAtEngine, s.EnginePremium, s.ResidualTol)
		}
		if !s.MinimalityPass {
			fmt.Fprintf(&b, "  solve minimality: residual %.4f at engine premium − $0.01, want < 0 (REQ-112 — a cent less must not satisfy the solve)\n",
				s.ResidualAtPMinus)
		}
		if !s.PremiumPass {
			fmt.Fprintf(&b, "  solve premium: workbook re-solve %.2f vs engine %.2f (|Δ| = %.4f > %.2f — DEC-105)\n",
				s.ResolvedPremium, s.EnginePremium, s.PremiumDelta, premiumTolerance)
		}
	}
	if rv := r.Reserve; rv != nil {
		if !rv.InvariantPass {
			fmt.Fprintf(&b, "  reserve invariant: at-issue zero-reserve residual %.6f at the engine Beta, want |residual| ≤ %.2f (DEC-206)\n",
				rv.InvariantResidual, rv.InvariantTol)
		}
		if !rv.SheetPass {
			fmt.Fprintf(&b, "  reserve sheet gate: %s — a demonstration-month stage or valuation-premium tie-out failed (see the Reserve sheet)\n", rv.SheetGate)
		}
		if !rv.BetaPass {
			fmt.Fprintf(&b, "  reserve beta: workbook re-solve %.4f vs engine %.4f (|Δ| = %.4f > %.2f — DEC-206)\n",
				rv.ResolvedBeta, rv.EngineBeta, rv.BetaDelta, betaTolerance)
		}
		if !rv.Vm20Pass {
			fmt.Fprintf(&b, "  vm20 sheet gate: %s — an NPR/DR/SR/reported tie-out failed (see the VM20 sheet)\n", rv.Vm20Gate)
		}
		if !rv.ModelRegPass {
			fmt.Fprintf(&b, "  model reg sheet gate: %s — a Model Reg chain tie-out failed (see the Reserve sheet's Model Reg rows). A FIRED gate is a verified state, not a failure (xxx-axxx retired the DEC-305 trap): the deficiency row is live in both states, so this FAIL means a row did not TIE — including a fired addition that disagrees with the engine's.\n", rv.ModelRegGate)
		}
		if !rv.GmpResidualPass {
			fmt.Fprintf(&b, "  gmp residual: %.4f at the engine GMP %.10f, want ≥ 0 (the engine GMP endows by construction)\n",
				rv.GmpResidualAtEngine, rv.GmpEngine)
		}
		if !rv.GmpMinimalityPass {
			fmt.Fprintf(&b, "  gmp minimality: residual %.4f at engine GMP − $0.01, want < 0 (a cent less must not endow the track)\n",
				rv.GmpResidualAtPMinus)
		}
		if !rv.GmpPass {
			fmt.Fprintf(&b, "  gmp re-solve: %.10f vs engine %.10f (rel Δ = %.2e > %.0e — design §5.2 RELATIVE tolerance)\n",
				rv.GmpResolved, rv.GmpEngine, rv.GmpRelDelta, gmpRelTolerance)
		}
		if !rv.AltGmpResidualPass {
			fmt.Fprintf(&b, "  alt-gmp residual: %.4f at the engine alt GMP %.10f, want ≥ 0 (the alt track endows by construction — REQ-304)\n",
				rv.AltGmpResidualAtEngine, rv.AltGmpEngine)
		}
		if !rv.AltGmpMinimalityPass {
			fmt.Fprintf(&b, "  alt-gmp minimality: residual %.4f at alt GMP − $0.01, want < 0 (a cent less must not endow the alt track)\n",
				rv.AltGmpResidualAtPMinus)
		}
		if !rv.AltGmpPass {
			fmt.Fprintf(&b, "  alt-gmp re-solve: %.10f vs engine %.10f (rel Δ = %.2e > %.0e)\n",
				rv.AltGmpResolved, rv.AltGmpEngine, rv.AltGmpRelDelta, gmpRelTolerance)
		}
	}
	return b.String()
}

// SampledMonths is the T-033 CI subset: months 1, 2, 12, then every 12th
// month, plus the final two — ~25 periods on a 240-month run.
func SampledMonths(n int) []int {
	seen := map[int]bool{}
	add := func(months ...int) {
		for _, m := range months {
			if m >= 1 && m <= n {
				seen[m] = true
			}
		}
	}
	add(1, 2, 12)
	for m := 24; m <= n; m += 12 {
		add(m)
	}
	add(n-1, n)
	out := make([]int, 0, len(seen))
	for m := range seen {
		out = append(out, m)
	}
	sort.Ints(out)
	return out
}

// emittedColumns returns the engine-column sets the PR-2 readers actually
// supply, for the T-032 coverage check. The flat set is the fixed
// ReadMonthlyPeriods projection; the trace set reflects which trace fields
// came back with rows.
func emittedColumns(traces TraceFields) (mp, trace map[string]bool) {
	mp = map[string]bool{
		"bom_account_value": true, "bom_inforce": true, "premium": true,
		"coi_charge": true, "expense_charges": true, "interest_credited": true,
		"death_benefit": true, "eom_account_value": true, "eom_inforce": true,
		"surrender_value": true,
		// maturity endowment on the maturity cycle (engine.rs project_ul /
		// alm step_one_policy; migration 05 column)
		"maturity_benefit": true,
	}
	trace = map[string]bool{}
	for field, vals := range traces {
		if len(vals) > 0 {
			trace[field] = true
		}
	}
	return mp, trace
}

// DiffFormulaValues compares recalculated formula values against engine
// values for every tie-out quantity over the given months (T-031). Pure —
// unit-testable without LibreOffice or ClickHouse.
func DiffFormulaValues(reg *Registry, formulaVals map[string]map[int]float64, periods []PeriodRow, traces TraceFields, months []int) ([]GateFailure, error) {
	order, err := reg.TopoOrder()
	if err != nil {
		return nil, err
	}
	var failures []GateFailure
	for _, qid := range order {
		e := reg.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		a, ok := AlignmentFor(qid)
		if !ok {
			return nil, fmt.Errorf("tie-out quantity %q has no alignment", qid)
		}
		tol := reg.GlobalTolerance
		if e.Tolerance != nil {
			tol = *e.Tolerance
		}
		for _, m := range months {
			fv, ok := formulaVals[qid][m]
			if !ok {
				return nil, fmt.Errorf("no recalculated value for %s month %d", qid, m)
			}
			ev, err := perContractValue(a, periods[m-1], traces)
			if err != nil {
				return nil, fmt.Errorf("%s month %d: %w", qid, m, err)
			}
			if d := fv - ev; d > tol || d < -tol {
				failures = append(failures, GateFailure{QID: qid, Month: m, Formula: fv, Engine: ev, Tolerance: tol})
			}
		}
	}
	return failures, nil
}

// GateOptions configures RunGate.
type GateOptions struct {
	Sampled bool   // T-033: restrict the diff to SampledMonths
	Soffice string // soffice path; "" = FindSoffice()
}

// RunGate executes the full gate on a saved workbook: coverage → headless
// recalc → error scan → per-quantity per-period diff. The returned report is
// populated even on failure; the error return is for infrastructure problems
// (soffice missing, unreadable file), not tie-out misses.
func RunGate(reg *Registry, cfg *WorkbookConfig, periods []PeriodRow, traces TraceFields, workbookPath string, opts GateOptions) (*GateReport, error) {
	report := &GateReport{}

	// T-032: coverage is checked before spending time on recalc.
	mp, trace := emittedColumns(traces)
	report.MissingCols = reg.MissingEngineColumns(mp, trace)

	soffice := opts.Soffice
	if soffice == "" {
		soffice = FindSoffice()
	}
	outDir, err := os.MkdirTemp("", "aw-gate-*")
	if err != nil {
		return nil, err
	}
	recalced, err := RecalcWorkbook(soffice, workbookPath, outDir)
	if err != nil {
		return nil, err
	}
	report.RecalcedPath = recalced

	f, err := excelize.OpenFile(recalced)
	if err != nil {
		return nil, fmt.Errorf("open recalculated workbook: %w", err)
	}
	defer f.Close()

	scanSheets := []string{SheetProjection, SheetTieOut}
	if cfg.Solve != nil {
		scanSheets = append(scanSheets, SheetSolveProjection, SheetSolve)
	}
	if cfg.Reserve != nil && cfg.Reserve.ModelReg != nil {
		scanSheets = append(scanSheets, SheetGmpProjection, SheetGmpCommutation,
			SheetAltMinGmpProjection, SheetAltMinGmpCommutation)
	}
	if report.ErrorCells, err = ScanErrorCells(f, scanSheets); err != nil {
		return nil, err
	}

	if opts.Sampled {
		report.Months = SampledMonths(cfg.ProjectionMonths)
	} else {
		report.Months = make([]int, cfg.ProjectionMonths)
		for i := range report.Months {
			report.Months[i] = i + 1
		}
	}

	formulaVals, err := readFormulaValues(f, reg, report.Months)
	if err != nil {
		return nil, err
	}
	if report.Failures, err = DiffFormulaValues(reg, formulaVals, periods, traces, report.Months); err != nil {
		return nil, err
	}

	// ── Solve phase (workbook-solve-for T-132) ──────────────────────
	if cfg.Solve != nil {
		report.Solve, err = runSolvePhase(cfg, workbookPath, recalced, soffice, outDir)
		if err != nil {
			return nil, fmt.Errorf("solve phase: %w", err)
		}
	}

	// ── Reserve phase (workbook-reserve-validation T-224) ────────────
	if cfg.Reserve != nil {
		report.Reserve, err = runReservePhase(cfg, workbookPath, recalced, soffice, outDir)
		if err != nil {
			return nil, fmt.Errorf("reserve phase: %w", err)
		}
	}
	return report, nil
}

// betaTolerance is DEC-206: |workbook Beta re-solve − engine Beta| ≤ $0.02.
const betaTolerance = 0.02

// ReserveGatePhase is the reserve phase of the gate: the LibreOffice-recalced
// at-issue invariant + the Reserve sheet's own PASS/FAIL gate (Layer 1), and
// the SolveSpec Beta re-solve compared against the engine (Layer 2).
type ReserveGatePhase struct {
	InvariantResidual float64 // recalced CrvmInvariantResidual (at the engine Beta)
	InvariantTol      float64
	InvariantPass     bool
	SheetGate         string // recalced ReserveGate cell
	SheetPass         bool
	EngineBeta        float64
	ResolvedBeta      float64 // Layer-2 SolveSpec re-solve over the live formulas
	BetaDelta         float64
	BetaPass          bool // ≤ betaTolerance (DEC-206)
	// VM-20 leg (PR-4): the recalced VM20 sheet gate. Empty + true when
	// the workbook carries no vm20 sheets.
	Vm20Gate string
	Vm20Pass bool
	// ul-model-reg-gmf leg (PR-3, T-332): the Model Reg section's sheet
	// gate, the GMP residual/minimality checks, and the NoSnap Layer-2
	// re-solve compared at RELATIVE tolerance (design §5.2 — never the
	// ±$0.02 illustrated tolerance; the precision ruling forbids implying
	// penny granularity on a GMP). All-true zero values when the workbook
	// carries no Model Reg section.
	ModelRegGate        string
	ModelRegPass        bool
	GmpEngine           float64
	GmpResidualAtEngine float64 // recalced GmpSolveResidual at GmpModal = engine
	GmpResidualPass     bool    // ≥ 0 (the engine GMP endows by construction)
	GmpResidualAtPMinus float64 // second recalc at engine − $0.01
	GmpMinimalityPass   bool    // < 0 (a cent below the GMP must not endow)
	GmpResolved         float64 // NoSnap re-solve over the live formulas, raw f64
	GmpRelDelta         float64 // |resolved − engine| / engine
	GmpPass             bool    // ≤ gmpRelTolerance
	// xxx-axxx leg (T-440): the ALT-MIN GMP checks. The Layer-1a residual
	// (the alt track endows at the engine's alt_min_gmp_modal) runs on
	// EVERY Model Reg workbook — it costs nothing, the main recalc already
	// evaluated it. The expensive legs (minimality recalc + NoSnap
	// re-solve) run only on FIRED gates (AltGateFired), where the alt
	// chain carries the deficiency addition the artifact ties.
	AltGateFired           bool
	AltGmpEngine           float64
	AltGmpResidualAtEngine float64 // recalced AltGmpSolveResidual at AltMinGmpModal = engine
	AltGmpResidualPass     bool    // ≥ 0
	AltGmpResidualAtPMinus float64 // second recalc at engine − $0.01 (fired only)
	AltGmpMinimalityPass   bool    // < 0 (fired only)
	AltGmpResolved         float64 // NoSnap re-solve (fired only)
	AltGmpRelDelta         float64
	AltGmpPass             bool // ≤ gmpRelTolerance (fired only)
}

// gmpRelTolerance is the ul-model-reg-gmf GMP comparison tolerance
// (spec design §5.2): |re-solve − engine| / engine ≤ 1e-6.
const gmpRelTolerance = 1e-6

// Pass reports whether the reserve phase allows the artifact to ship.
func (r *ReserveGatePhase) Pass() bool {
	return r.InvariantPass && r.SheetPass && r.BetaPass && r.Vm20Pass &&
		r.ModelRegPass && r.GmpResidualPass && r.GmpMinimalityPass && r.GmpPass &&
		r.AltGmpResidualPass && r.AltGmpMinimalityPass && r.AltGmpPass
}

// runReservePhase executes the reserve checks: Layer 1 reads the
// LibreOffice-recalced invariant residual and the Reserve sheet's gate cell;
// Layer 2 re-solves Beta by driving the negated invariant (BetaSolveResidual)
// through SolveSpec, then restores the engine Beta on the artifact. The
// ul-model-reg-gmf leg (T-332) adds the Model Reg sheet gate, the GMP
// residual + minimality passes, and the NoSnap GMP re-solve at relative
// tolerance.
func runReservePhase(cfg *WorkbookConfig, workbookPath, recalcedPath, soffice, scratchDir string) (*ReserveGatePhase, error) {
	r := &ReserveGatePhase{
		InvariantTol: cfg.Reserve.InvariantTol(),
		EngineBeta:   cfg.Reserve.EngineBeta,
		// All-pass defaults for the optional legs (overwritten when present).
		ModelRegPass: true, GmpResidualPass: true, GmpMinimalityPass: true, GmpPass: true,
		AltGmpResidualPass: true, AltGmpMinimalityPass: true, AltGmpPass: true,
	}

	conv, err := excelize.OpenFile(recalcedPath)
	if err != nil {
		return nil, err
	}
	r.InvariantResidual, err = readNamedFloat(conv, "CrvmInvariantResidual")
	if err != nil {
		conv.Close()
		return nil, fmt.Errorf("invariant residual: %w", err)
	}
	sheet, cell, err := definedNameCell(conv, "ReserveGate")
	if err != nil {
		conv.Close()
		return nil, err
	}
	r.SheetGate, err = conv.GetCellValue(sheet, cell)
	if err != nil {
		conv.Close()
		return nil, err
	}
	// VM-20 leg (PR-4): the VM20 sheet's own gate, present only on vm20
	// workbooks.
	r.Vm20Pass = true
	if cfg.Reserve.Vm20 != nil {
		vSheet, vCell, err := definedNameCell(conv, "Vm20Gate")
		if err != nil {
			conv.Close()
			return nil, err
		}
		r.Vm20Gate, err = conv.GetCellValue(vSheet, vCell)
		if err != nil {
			conv.Close()
			return nil, err
		}
		r.Vm20Pass = r.Vm20Gate == "PASS"
	}
	// ul-model-reg-gmf leg (T-332), Layer 1a: the Model Reg sheet gate and
	// the GMP residual at the engine value (the workbook ships with
	// GmpModal = engine, so the main recalc already evaluated it).
	if cfg.Reserve.ModelReg != nil {
		mSheet, mCell, err := definedNameCell(conv, "ModelRegGate")
		if err != nil {
			conv.Close()
			return nil, err
		}
		r.ModelRegGate, err = conv.GetCellValue(mSheet, mCell)
		if err != nil {
			conv.Close()
			return nil, err
		}
		r.ModelRegPass = r.ModelRegGate == "PASS"
		r.GmpEngine = cfg.Reserve.ModelReg.GmpModal
		r.GmpResidualAtEngine, err = readNamedFloat(conv, "GmpSolveResidual")
		if err != nil {
			conv.Close()
			return nil, fmt.Errorf("gmp residual at engine: %w", err)
		}
		r.GmpResidualPass = r.GmpResidualAtEngine >= 0
		// xxx-axxx (T-440), Layer 1a for the ALT chain — free on every
		// Model Reg workbook (the main recalc evaluated the alt sheets).
		r.AltGateFired = cfg.Reserve.ModelReg.GateFired()
		r.AltGmpEngine = cfg.Reserve.ModelReg.AltMinGmpModal
		r.AltGmpResidualAtEngine, err = readNamedFloat(conv, "AltGmpSolveResidual")
		if err != nil {
			conv.Close()
			return nil, fmt.Errorf("alt-gmp residual at engine: %w", err)
		}
		r.AltGmpResidualPass = r.AltGmpResidualAtEngine >= 0
	}
	conv.Close()
	r.InvariantPass = r.InvariantResidual >= -r.InvariantTol && r.InvariantResidual <= r.InvariantTol
	r.SheetPass = r.SheetGate == "PASS"

	// Layer 2 — re-solve Beta over the live formulas (in-process calc).
	f, err := excelize.OpenFile(workbookPath)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	res, err := Solve(f, SolveSpec{
		Name:          "crvm_beta",
		ChangingName:  "CrvmBetaInput",
		ResidualCell:  "BetaSolveResidual",
		Lo:            0,
		Hi:            2 * r.EngineBeta,
		Tolerance:     0.005,
		MaxIterations: 200,
	})
	if err != nil {
		return nil, fmt.Errorf("beta re-solve: %w", err)
	}
	r.ResolvedBeta = res.Value
	r.BetaDelta = r.ResolvedBeta - r.EngineBeta
	if r.BetaDelta < 0 {
		r.BetaDelta = -r.BetaDelta
	}
	r.BetaPass = r.BetaDelta <= betaTolerance

	// ul-model-reg-gmf leg (T-332), Layers 1b + 2 on the same open file.
	if cfg.Reserve.ModelReg != nil {
		// Layer 1b — minimality: a penny below the engine GMP must not
		// endow (second LibreOffice pass, mirroring the solve leg).
		r.GmpResidualAtPMinus, err = recalcNamedResidual(f, soffice, scratchDir, "gmp-pminus",
			"GmpModal", "GmpSolveResidual", r.GmpEngine-0.01)
		if err != nil {
			return nil, fmt.Errorf("gmp minimality pass: %w", err)
		}
		r.GmpMinimalityPass = r.GmpResidualAtPMinus < 0

		// Layer 2 — NoSnap re-solve at raw f64 (REQ-302: the GMP is never
		// snapped), compared at RELATIVE tolerance.
		gmpRes, err := Solve(f, SolveSpec{
			Name:          "guaranteed_maturity_premium",
			ChangingName:  "GmpModal",
			ResidualCell:  "GmpSolveResidual",
			Lo:            0,
			Hi:            2 * r.GmpEngine,
			Tolerance:     r.GmpEngine * 1e-9,
			MaxIterations: 200,
			NoSnap:        true,
		})
		if err != nil {
			return nil, fmt.Errorf("gmp re-solve: %w", err)
		}
		r.GmpResolved = gmpRes.Value
		r.GmpRelDelta = (r.GmpResolved - r.GmpEngine) / r.GmpEngine
		if r.GmpRelDelta < 0 {
			r.GmpRelDelta = -r.GmpRelDelta
		}
		r.GmpPass = r.GmpRelDelta <= gmpRelTolerance

		// Restore the engine GMP on the shipped artifact at full f64.
		gSheet, gCell, err := definedNameCell(f, "GmpModal")
		if err != nil {
			return nil, err
		}
		if err := f.SetCellFloat(gSheet, gCell, r.GmpEngine, -1, 64); err != nil {
			return nil, err
		}

		// xxx-axxx (T-440): the FIRED-gate legs — the alt chain carries the
		// deficiency addition the artifact ties, so it earns the same
		// minimality + NoSnap re-solve treatment as the basic GMP. Closed
		// gates skip them (the Layer-1a residual above still verified the
		// alt track endows) to keep the ~21 s LibreOffice pass off the
		// closed-golden wall time.
		if r.AltGateFired {
			r.AltGmpResidualAtPMinus, err = recalcNamedResidual(f, soffice, scratchDir, "altgmp-pminus",
				"AltMinGmpModal", "AltGmpSolveResidual", r.AltGmpEngine-0.01)
			if err != nil {
				return nil, fmt.Errorf("alt-gmp minimality pass: %w", err)
			}
			r.AltGmpMinimalityPass = r.AltGmpResidualAtPMinus < 0

			altRes, err := Solve(f, SolveSpec{
				Name:          "alt_min_guaranteed_maturity_premium",
				ChangingName:  "AltMinGmpModal",
				ResidualCell:  "AltGmpSolveResidual",
				Lo:            0,
				Hi:            2 * r.AltGmpEngine,
				Tolerance:     r.AltGmpEngine * 1e-9,
				MaxIterations: 200,
				NoSnap:        true,
			})
			if err != nil {
				return nil, fmt.Errorf("alt-gmp re-solve: %w", err)
			}
			r.AltGmpResolved = altRes.Value
			r.AltGmpRelDelta = (r.AltGmpResolved - r.AltGmpEngine) / r.AltGmpEngine
			if r.AltGmpRelDelta < 0 {
				r.AltGmpRelDelta = -r.AltGmpRelDelta
			}
			r.AltGmpPass = r.AltGmpRelDelta <= gmpRelTolerance

			aSheet, aCell, err := definedNameCell(f, "AltMinGmpModal")
			if err != nil {
				return nil, err
			}
			if err := f.SetCellFloat(aSheet, aCell, r.AltGmpEngine, -1, 64); err != nil {
				return nil, err
			}
		}
	}

	// Restore the engine Beta on the shipped artifact (Solve left the
	// changing cell at the resolved value).
	inSheet, inCell, err := definedNameCell(f, "CrvmBetaInput")
	if err != nil {
		return nil, err
	}
	if err := f.SetCellFloat(inSheet, inCell, r.EngineBeta, -1, 64); err != nil {
		return nil, err
	}
	if err := f.SaveAs(workbookPath); err != nil {
		return nil, fmt.Errorf("restore engine beta on artifact: %w", err)
	}
	return r, nil
}

// recalcNamedResidual saves the workbook to a temp path with the named
// changing cell set to value, runs the independent LibreOffice recalc, and
// returns the recalculated residual defined-name value (the generic form of
// recalcResidual, for the ul-model-reg-gmf GMP leg).
func recalcNamedResidual(f *excelize.File, soffice, dir, tag, changingName, residualName string, value float64) (float64, error) {
	sheet, cell, err := definedNameCell(f, changingName)
	if err != nil {
		return 0, err
	}
	if err := f.SetCellFloat(sheet, cell, value, -1, 64); err != nil {
		return 0, err
	}
	tmp := filepath.Join(dir, tag+".xlsx")
	if err := f.SaveAs(tmp); err != nil {
		return 0, err
	}
	recalced, err := RecalcWorkbook(soffice, tmp, filepath.Join(dir, tag+"-out"))
	if err != nil {
		return 0, err
	}
	conv, err := excelize.OpenFile(recalced)
	if err != nil {
		return 0, err
	}
	defer conv.Close()
	return readNamedFloat(conv, residualName)
}

// recalcResidual saves the workbook to a temp path with SolvePremium set to
// premium, runs the independent LibreOffice recalc, and returns the
// recalculated ResidualCell value.
func recalcResidual(f *excelize.File, soffice, dir, tag string, premium float64) (float64, error) {
	sheet, cell, err := definedNameCell(f, "SolvePremium")
	if err != nil {
		return 0, err
	}
	if err := f.SetCellFloat(sheet, cell, premium, -1, 64); err != nil {
		return 0, err
	}
	tmp := filepath.Join(dir, tag+".xlsx")
	if err := f.SaveAs(tmp); err != nil {
		return 0, err
	}
	recalced, err := RecalcWorkbook(soffice, tmp, filepath.Join(dir, tag+"-out"))
	if err != nil {
		return 0, err
	}
	conv, err := excelize.OpenFile(recalced)
	if err != nil {
		return 0, err
	}
	defer conv.Close()
	return readNamedFloat(conv, "ResidualCell")
}

// readNamedFloat reads the (cached) numeric value of a defined-name cell.
func readNamedFloat(f *excelize.File, name string) (float64, error) {
	sheet, cell, err := definedNameCell(f, name)
	if err != nil {
		return 0, err
	}
	raw, err := f.GetCellValue(sheet, cell, excelize.Options{RawCellValue: true})
	if err != nil {
		return 0, err
	}
	v, err := strconv.ParseFloat(raw, 64)
	if err != nil {
		return 0, fmt.Errorf("%s (%s!%s) = %q, not numeric", name, sheet, cell, raw)
	}
	return v, nil
}

// runSolvePhase executes Layer 1 (residual at the engine premium from the
// existing recalc + the second-pass minimality residual at engine − $0.01)
// and Layer 2 (the Go re-solve, its value LibreOffice-verified), writes the
// gate-filled inputs back into the artifact (ResidualAtPMinus,
// ResolvedPremium, provenance; SolvePremium reset to the engine value), and
// returns the checks.
func runSolvePhase(cfg *WorkbookConfig, workbookPath, recalcedPath, soffice, scratchDir string) (*SolveGate, error) {
	s := &SolveGate{
		EnginePremium: cfg.Solve.SolvedPremium,
		ResidualTol:   cfg.ResidualTol,
	}

	// Layer 1a — residual at the engine premium, from the recalc the tie-out
	// phase already ran (the workbook ships with SolvePremium = engine).
	conv, err := excelize.OpenFile(recalcedPath)
	if err != nil {
		return nil, err
	}
	s.ResidualAtEngine, err = readNamedFloat(conv, "ResidualCell")
	conv.Close()
	if err != nil {
		return nil, fmt.Errorf("residual at engine premium: %w", err)
	}
	s.ResidualPass = s.ResidualAtEngine >= -s.ResidualTol

	f, err := excelize.OpenFile(workbookPath)
	if err != nil {
		return nil, err
	}
	defer f.Close()

	// Layer 1b — minimality: second LibreOffice pass at engine − $0.01
	// (REQ-112: one cent below the solved premium must not satisfy the solve).
	s.ResidualAtPMinus, err = recalcResidual(f, soffice, scratchDir, "solve-pminus", s.EnginePremium-0.01)
	if err != nil {
		return nil, fmt.Errorf("minimality pass: %w", err)
	}
	s.MinimalityPass = s.ResidualAtPMinus < 0

	// Layer 2 — Go re-solve over the live formulas (in-process calc), then
	// the resolved value's residual re-verified through LibreOffice.
	res, err := Solve(f, SolveSpec{
		Name:          "endowment_premium",
		ChangingName:  "SolvePremium",
		ResidualCell:  "ResidualCell",
		Lo:            0,
		Hi:            2 * s.EnginePremium,
		Tolerance:     0.005, // half-penny, the engine's bracket criterion
		MaxIterations: 200,
	})
	if err != nil {
		return nil, fmt.Errorf("re-solve: %w", err)
	}
	s.ResolveResult = res
	s.ResolvedPremium = res.Value
	s.PremiumDelta = res.Value - s.EnginePremium
	if s.PremiumDelta < 0 {
		s.PremiumDelta = -s.PremiumDelta
	}
	s.PremiumPass = s.PremiumDelta <= premiumTolerance

	s.ResolvedResidual, err = recalcResidual(f, soffice, scratchDir, "solve-resolved", s.ResolvedPremium)
	if err != nil {
		return nil, fmt.Errorf("resolved-premium verification pass: %w", err)
	}

	// Write the gate-filled inputs into the shipped artifact and restore
	// SolvePremium to the engine value (the artifact's cached formula values
	// were recalculated at the engine premium; Excel/LibreOffice recompute
	// the dependent cells on open).
	writeNamed := func(name string, value any) error {
		sheet, cell, err := definedNameCell(f, name)
		if err != nil {
			return err
		}
		return f.SetCellValue(sheet, cell, value)
	}
	if err := writeNamed("ResidualAtPMinus", s.ResidualAtPMinus); err != nil {
		return nil, err
	}
	if err := writeNamed("ResolvedPremium", s.ResolvedPremium); err != nil {
		return nil, err
	}
	if err := writeNamed("ResolveProvenance", res.Provenance()); err != nil {
		return nil, err
	}
	if err := writeNamed("SolvePremium", s.EnginePremium); err != nil {
		return nil, err
	}
	if err := f.SaveAs(workbookPath); err != nil {
		return nil, fmt.Errorf("write gate results into artifact: %w", err)
	}
	return s, nil
}

// readFormulaValues extracts the recalculated (cached) Projection values for
// every tie-out quantity over the given months.
func readFormulaValues(f *excelize.File, reg *Registry, months []int) (map[string]map[int]float64, error) {
	order, err := reg.TopoOrder()
	if err != nil {
		return nil, err
	}
	cols := make(map[string]string, len(order))
	for i, qid := range order {
		letter, err := excelize.ColumnNumberToName(i + 1)
		if err != nil {
			return nil, err
		}
		cols[qid] = letter
	}
	out := map[string]map[int]float64{}
	for _, qid := range order {
		e := reg.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		out[qid] = make(map[int]float64, len(months))
		for _, m := range months {
			cell := projCell(cols, qid, m)
			raw, err := f.GetCellValue(SheetProjection, cell, excelize.Options{RawCellValue: true})
			if err != nil {
				return nil, err
			}
			v, err := strconv.ParseFloat(raw, 64)
			if err != nil {
				return nil, fmt.Errorf("%s month %d (%s!%s): recalculated value %q is not numeric", qid, m, SheetProjection, cell, raw)
			}
			out[qid][m] = v
		}
	}
	return out, nil
}
