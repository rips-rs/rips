//go:build integration

package auditworkbook

// T-024: end-to-end workbook build for the golden policy from the PR-2
// readers, with two recalc verifications:
//
//  1. In-process: excelize's own formula engine (CalcCellValue) recomputes
//     sampled Projection cells, compared against the engine's per-contract
//     values within tolerance. No external dependency — this is the everyday
//     tie-out check.
//  2. Headless LibreOffice: when `soffice` is installed, the saved workbook
//     is round-tripped through a headless convert (which computes and caches
//     formula results), reopened data-only, scanned for Excel error values,
//     and the TieOutGate cell must read PASS. Skipped with a named skip when
//     LibreOffice is absent (the PR-4 CI gate installs it).

import (
	"context"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
	"github.com/xuri/excelize/v2"
)

// sampledMonths mirrors the PR-4 --sampled selection: endpoints, a policy-year
// boundary pair, and every 12th month.
func sampledMonths(n int) []int {
	months := []int{1, 2, 12, 13}
	for m := 24; m <= n; m += 12 {
		months = append(months, m)
	}
	if n > 1 {
		months = append(months, n-1, n)
	}
	seen := map[int]bool{}
	var out []int
	for _, m := range months {
		if m >= 1 && m <= n && !seen[m] {
			seen[m] = true
			out = append(out, m)
		}
	}
	return out
}

func TestWorkbookGoldenEndToEnd(t *testing.T) {
	conn := testConn(t)
	runID := goldenRunID(t, conn)
	ctx := context.Background()

	dataDir, runConfig := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, runConfig)
	if err != nil {
		t.Fatalf("LoadWorkbookConfig: %v", err)
	}
	periods, err := ReadMonthlyPeriods(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadMonthlyPeriods: %v", err)
	}
	traces, err := ReadTraceFields(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadTraceFields: %v", err)
	}
	commit, err := ReadTraceEngineVersion(ctx, conn, runID)
	if err != nil {
		t.Fatalf("ReadTraceEngineVersion: %v", err)
	}

	reg := MVPRegistry()
	f, err := BuildWorkbook(reg, cfg, periods, traces, Provenance{
		RunID: runID, PolicyID: goldenPolicyID, Commit: commit, Generated: time.Now().UTC(),
	})
	if err != nil {
		t.Fatalf("BuildWorkbook: %v", err)
	}

	outPath := filepath.Join(t.TempDir(), "golden_audit_workbook.xlsx")
	if keep := os.Getenv("AW_WORKBOOK_OUT"); keep != "" {
		outPath = keep
	}
	if err := f.SaveAs(outPath); err != nil {
		t.Fatalf("SaveAs: %v", err)
	}
	t.Logf("workbook written to %s", outPath)

	// Recalc against the REOPENED file — the serialized form is what a
	// reviewer's Excel sees (and excelize's calc engine exact-match VLOOKUP
	// behaves canonically on deserialized numeric cells).
	f, err = excelize.OpenFile(outPath)
	if err != nil {
		t.Fatalf("reopen saved workbook: %v", err)
	}
	defer f.Close()

	// ── In-process recalc tie-out on sampled months ─────────────────────
	order, err := reg.TopoOrder()
	if err != nil {
		t.Fatal(err)
	}
	cols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cols[qid] = letter
	}
	for _, qid := range order {
		e := reg.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		a, _ := AlignmentFor(qid)
		tol := reg.GlobalTolerance
		if e.Tolerance != nil {
			tol = *e.Tolerance
		}
		for _, m := range sampledMonths(cfg.ProjectionMonths) {
			cell := cols[qid] + strconv.Itoa(projDataStart+m-1)
			calc, err := f.CalcCellValue(SheetProjection, cell, excelize.Options{RawCellValue: true})
			if err != nil {
				t.Fatalf("CalcCellValue %s (%s month %d): %v", cell, qid, m, err)
			}
			got, err := strconv.ParseFloat(calc, 64)
			if err != nil {
				t.Fatalf("%s month %d: CalcCellValue returned %q, not numeric", qid, m, calc)
			}
			want, err := perContractValue(a, periods[m-1], traces)
			if err != nil {
				t.Fatal(err)
			}
			if diff := got - want; diff > tol || diff < -tol {
				t.Errorf("TIE-OUT FAIL %s month %d: workbook %.6f vs engine %.6f (|Δ|=%.6f > %g)",
					qid, m, got, want, math.Abs(diff), tol)
			}
		}
	}

	// ── Headless LibreOffice recalc + full-period gate (T-030/T-031) ────
	if FindSoffice() == "" {
		t.Skip("soffice not installed — install LibreOffice to run the recalc gate locally")
	}
	report, err := RunGate(reg, cfg, periods, traces, outPath, GateOptions{})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	if !report.Pass() {
		t.Fatalf("full-period gate failed:\n%s", report.String())
	}
	if len(report.Months) != cfg.ProjectionMonths {
		t.Errorf("gate verified %d months, want %d", len(report.Months), cfg.ProjectionMonths)
	}

	// The workbook's own gate cell must read PASS after the recalc.
	conv, err := excelize.OpenFile(report.RecalcedPath)
	if err != nil {
		t.Fatalf("reopen recalculated workbook: %v", err)
	}
	defer conv.Close()
	rows, err := conv.GetRows(SheetTieOut)
	if err != nil {
		t.Fatal(err)
	}
	gate := ""
	for _, row := range rows {
		if len(row) >= 6 && strings.HasPrefix(row[0], "TIE-OUT GATE") {
			gate = row[5]
		}
	}
	if gate != "PASS" {
		t.Errorf("TieOutGate = %q after LibreOffice recalc, want PASS", gate)
	}
}

// T-030 verify: a deliberate =1/0 in a Projection cell is reported with its
// address. T-031 verify: a deliberately wrong formula produces a failure
// naming the QID and the first failing period.
func TestGateCatchesDeliberateErrors(t *testing.T) {
	conn := testConn(t)
	runID := goldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed")
	}
	ctx := context.Background()
	dataDir, runConfig := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, runConfig)
	if err != nil {
		t.Fatal(err)
	}
	periods, err := ReadMonthlyPeriods(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatal(err)
	}
	traces, err := ReadTraceFields(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatal(err)
	}

	// Sabotage the registry: eom_av forgets to subtract COI.
	reg := MVPRegistry()
	e := reg.Entries["eom_av"]
	e.Template = "={av_after_pe}+{interest}"
	reg.Entries["eom_av"] = e

	f, err := BuildWorkbook(reg, cfg, periods, traces, Provenance{RunID: runID, PolicyID: goldenPolicyID, Commit: "sabotage"})
	if err != nil {
		t.Fatal(err)
	}
	// And a deliberate divide-by-zero in a spare Projection cell.
	if err := f.SetCellFormula(SheetProjection, "ZZ5", "=1/0"); err != nil {
		t.Fatal(err)
	}
	outPath := filepath.Join(t.TempDir(), "sabotaged.xlsx")
	if err := f.SaveAs(outPath); err != nil {
		t.Fatal(err)
	}

	report, err := RunGate(reg, cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	if report.Pass() {
		t.Fatal("gate passed a sabotaged workbook")
	}
	foundDiv := false
	for _, ce := range report.ErrorCells {
		if ce.Sheet == SheetProjection && ce.Cell == "ZZ5" && ce.Value == "#DIV/0!" {
			foundDiv = true
		}
	}
	if !foundDiv {
		t.Errorf("error scan did not name Projection!ZZ5 #DIV/0!; got %v", report.ErrorCells)
	}
	if len(report.Failures) == 0 {
		t.Fatal("diff produced no failures for the sabotaged eom_av")
	}
	first := report.Failures[0]
	if first.QID != "beg_av" && first.QID != "eom_av" {
		// beg_av inherits the error from month 2 via {prev:eom_av};
		// either name identifies the corruption, both must be present.
		t.Errorf("first failure names %s month %d, want eom_av (or its beg_av propagation)", first.QID, first.Month)
	}
	named := map[string]bool{}
	for _, fl := range report.Failures {
		named[fl.QID] = true
	}
	if !named["eom_av"] {
		t.Errorf("failure report does not name eom_av; named %v", named)
	}
}

// solveGoldenRunID discovers the golden SOLVE run (a run carrying a
// solved_endowment_premium trace record for the golden policy), or pins it
// via AW_SOLVE_RUN_ID. Skips when none exists.
func solveGoldenRunID(t *testing.T, conn clickhouse.Conn) uuid.UUID {
	t.Helper()
	if pinned := os.Getenv("AW_SOLVE_RUN_ID"); pinned != "" {
		rid, err := uuid.Parse(pinned)
		if err != nil {
			t.Fatalf("AW_SOLVE_RUN_ID %q: %v", pinned, err)
		}
		return rid
	}
	var runIDStr string
	err := conn.QueryRow(context.Background(), fmt.Sprintf(`
		SELECT toString(run_id)
		FROM policy_calculation_trace
		WHERE policy_id = '%s' AND field = 'solved_endowment_premium'
		ORDER BY insert_time DESC
		LIMIT 1
	`, goldenPolicyID)).Scan(&runIDStr)
	if err != nil || runIDStr == "" {
		t.Skip("no golden solve run found in ClickHouse — run data/sample_runs/golden_solve_run.json first (GOLDEN.md)")
	}
	rid, err := uuid.Parse(runIDStr)
	if err != nil {
		t.Skipf("parse run_id %q: %v", runIDStr, err)
	}
	return rid
}

// workbook-solve-for PR-2 end-to-end (T-120/T-121/T-122 verifies on the
// golden solve run): the 6-sheet workbook builds from live readers, the
// run-horizon tie-out (now including surrender_charge / surrender_value)
// passes through the LibreOffice recalc, the recalculated Solve sheet shows
// residual PASS at the engine's solved premium, and the bind-guard is 0.
func TestSolveWorkbookGoldenEndToEnd(t *testing.T) {
	conn := testConn(t)
	runID := solveGoldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed — the Solve sheet verification runs on the LibreOffice recalc")
	}
	ctx := context.Background()

	dataDir, _ := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, filepath.Join(dataDir, "sample_runs", "golden_solve_run.json"))
	if err != nil {
		t.Fatalf("LoadWorkbookConfig: %v", err)
	}
	periods, err := ReadMonthlyPeriods(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadMonthlyPeriods: %v", err)
	}
	traces, err := ReadTraceFields(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadTraceFields: %v", err)
	}
	solved, err := ReadSolvedEndowmentPremium(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadSolvedEndowmentPremium: %v", err)
	}
	t.Logf("engine solved endowment premium: %.2f", solved)
	cfg.Solve = &SolveInputs{SolvedPremium: solved}
	// The solve run states zero premium and marches at the solved value —
	// the run-horizon Projection must too (mirrors cmd/audit-workbook).
	if cfg.AnnualPremium == 0 {
		cfg.AnnualPremium = solved
	}

	reg := MVPRegistry()
	start := time.Now()
	f, err := BuildWorkbook(reg, cfg, periods, traces, Provenance{
		RunID: runID, PolicyID: goldenPolicyID, Commit: "solve-golden", Generated: time.Now().UTC(),
	})
	if err != nil {
		t.Fatalf("BuildWorkbook: %v", err)
	}
	t.Logf("6-sheet solve workbook built in %s (NFR-101)", time.Since(start))

	outPath := filepath.Join(t.TempDir(), "golden_solve_workbook.xlsx")
	if keep := os.Getenv("AW_WORKBOOK_OUT"); keep != "" {
		outPath = keep
	}
	if err := f.SaveAs(outPath); err != nil {
		t.Fatalf("SaveAs: %v", err)
	}

	// Full gate on the run-horizon tie-out — 10 quantities including
	// surrender_charge / surrender_value (T-120 verify: REQ-113/114) — plus
	// the T-132 solve phase (two-pass minimality + Go re-solve, DEC-105).
	gateStart := time.Now()
	report, err := RunGate(reg, cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	t.Logf("gate incl. solve phase: %s", time.Since(gateStart))
	if !report.Pass() {
		t.Fatalf("gate failed on the solve golden:\n%s", report.String())
	}
	sg := report.Solve
	if sg == nil {
		t.Fatal("gate ran without the solve phase on a solve workbook")
	}
	if !sg.ResidualPass || sg.ResidualAtEngine < -cfg.ResidualTol {
		t.Errorf("solve residual = %.4f (pass %v), want >= -%.2f", sg.ResidualAtEngine, sg.ResidualPass, cfg.ResidualTol)
	}
	if !sg.MinimalityPass || sg.ResidualAtPMinus >= 0 {
		t.Errorf("minimality: residual at P-0.01 = %.2f (pass %v), want < 0", sg.ResidualAtPMinus, sg.MinimalityPass)
	}
	if !sg.PremiumPass {
		t.Errorf("re-solve %.2f vs engine %.2f: |delta| = %.4f > 0.02 (DEC-105)", sg.ResolvedPremium, sg.EnginePremium, sg.PremiumDelta)
	}
	if sg.ResolvedResidual < 0 {
		t.Errorf("LibreOffice-verified residual at the resolved premium = %.4f, want >= 0", sg.ResolvedResidual)
	}
	t.Logf("solve gate: residual %.4f; minimality %.2f; re-solve %.2f (%s); verified residual %.4f",
		sg.ResidualAtEngine, sg.ResidualAtPMinus, sg.ResolvedPremium, sg.ResolveResult.Provenance(), sg.ResolvedResidual)

	// The shipped artifact carries the gate-filled inputs.
	shipped, err := excelize.OpenFile(outPath)
	if err != nil {
		t.Fatal(err)
	}
	defer shipped.Close()
	if v, err := readNamedFloat(shipped, "ResolvedPremium"); err != nil || v != sg.ResolvedPremium {
		t.Errorf("artifact ResolvedPremium = %v (err %v), want %v", v, err, sg.ResolvedPremium)
	}
	if v, err := readNamedFloat(shipped, "SolvePremium"); err != nil || v != sg.EnginePremium {
		t.Errorf("artifact SolvePremium = %v (err %v), want the engine premium %v restored", v, err, sg.EnginePremium)
	}

	// The Solve sheet after the INDEPENDENT LibreOffice recalc: residual at
	// the engine's solved premium passes DEC-105, and the bind-guard is 0
	// (the golden projection is affine in premium — no MAX-branch flips).
	conv, err := excelize.OpenFile(report.RecalcedPath)
	if err != nil {
		t.Fatalf("reopen recalculated workbook: %v", err)
	}
	defer conv.Close()
	cellF := func(cell string) float64 {
		raw, err := conv.GetCellValue(SheetSolve, cell, excelize.Options{RawCellValue: true})
		if err != nil {
			t.Fatalf("read Solve!%s: %v", cell, err)
		}
		v, err := strconv.ParseFloat(raw, 64)
		if err != nil {
			t.Fatalf("Solve!%s = %q, not numeric", cell, raw)
		}
		return v
	}
	residual := cellF("B12") // ResidualCell (effective — early-lapse aware)
	if residual < -cfg.ResidualTol {
		t.Errorf("residual at engine premium = %.4f, want >= -%.2f (DEC-105)", residual, cfg.ResidualTol)
	}
	if verdict, _ := conv.GetCellValue(SheetSolve, "B13"); verdict != "PASS" {
		t.Errorf("Solve verdict = %q after LibreOffice recalc, want PASS", verdict)
	}
	minAV := cellF("B10")
	if minAV < 0 {
		t.Errorf("min EOM AV at the engine premium = %.4f, want >= 0 (the solved policy survives to maturity)", minAV)
	}
	// On the real golden the corridor branch flips between the twin sets at
	// high attained ages, so the projection is NOT affine over the $1000
	// twin step — the bind-guard's whole job is to report that, and the
	// status cell must carry the warning (the engine / Go re-solve are
	// authoritative; the closed form self-flags as approximate).
	guard := cellF("B22")
	if guard <= 0 {
		t.Errorf("bind-guard = %v on the golden — corridor flips between the twins are expected at maturity ages", guard)
	}
	if status, _ := conv.GetCellValue(SheetSolve, "B23"); !strings.Contains(status, "WARNING") {
		t.Errorf("closed-form status = %q, want the bind-guard WARNING (guard = %v)", status, guard)
	}
	closedForm := cellF("B21")
	if closedForm > solved+1.0 {
		// The endowment-crossing root can sit BELOW the engine premium when
		// the survival (no-lapse) constraint binds — never above it.
		t.Errorf("closed-form P* = %.4f above engine %.4f — the raw-residual root cannot exceed the solved premium", closedForm, solved)
	}
	t.Logf("residual(P_engine) = %.4f; minEomAV = %.2f; bind-guard = %.0f; endowment-crossing P* = %.4f", residual, minAV, guard, closedForm)

	// (Layer-1 minimality now runs inside the gate's solve phase above.)
}

// T-132 sabotage: with the engine premium input perturbed +$5, the gate's
// solve phase must FAIL naming the minimality and premium checks (the
// run-horizon tie-out is untouched — the sabotage is isolated to the Solve
// sheets' engine-premium input).
func TestSolveGateCatchesPerturbedEnginePremium(t *testing.T) {
	conn := testConn(t)
	runID := solveGoldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed")
	}
	ctx := context.Background()

	dataDir, _ := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, filepath.Join(dataDir, "sample_runs", "golden_solve_run.json"))
	if err != nil {
		t.Fatal(err)
	}
	periods, err := ReadMonthlyPeriods(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatal(err)
	}
	traces, err := ReadTraceFields(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatal(err)
	}
	solved, err := ReadSolvedEndowmentPremium(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatal(err)
	}
	cfg.Solve = &SolveInputs{SolvedPremium: solved + 5.0} // the sabotage
	cfg.AnnualPremium = solved                            // run-horizon sheet stays engine-true

	f, err := BuildWorkbook(MVPRegistry(), cfg, periods, traces, Provenance{
		RunID: runID, PolicyID: goldenPolicyID, Commit: "solve-sabotage", Generated: time.Now().UTC(),
	})
	if err != nil {
		t.Fatal(err)
	}
	outPath := filepath.Join(t.TempDir(), "solve_sabotaged.xlsx")
	if err := f.SaveAs(outPath); err != nil {
		t.Fatal(err)
	}

	report, err := RunGate(MVPRegistry(), cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	if report.Pass() {
		t.Fatal("gate passed a workbook whose engine premium input was perturbed +$5")
	}
	sg := report.Solve
	if sg == nil {
		t.Fatal("no solve phase ran")
	}
	if sg.MinimalityPass {
		t.Errorf("minimality passed at engine+5: residual at P-0.01 = %.2f (a cent below an inflated premium still satisfies the solve)", sg.ResidualAtPMinus)
	}
	if sg.PremiumPass {
		t.Errorf("premium comparison passed: re-solve %.2f vs perturbed %.2f", sg.ResolvedPremium, sg.EnginePremium)
	}
	out := report.String()
	for _, want := range []string{"solve minimality", "solve premium"} {
		if !strings.Contains(out, want) {
			t.Errorf("gate report does not name %q:\n%s", want, out)
		}
	}
}

// reserveGoldenRunID discovers the golden RESERVE run (a run carrying
// breakdown rows for the demonstration basis), or pins it via
// AW_RESERVE_RUN_ID. Skips when none exists.
func reserveGoldenRunID(t *testing.T, conn clickhouse.Conn) uuid.UUID {
	// The standard golden marches 3,600/yr = 300/month — the premium
	// discriminates it from the DEFICIENT golden (275/month) which emits
	// the same breakdown shape.
	return reserveRunIDByPremium(t, conn, "AW_RESERVE_RUN_ID", 300.0, "data/sample_runs/golden_reserve_run.json")
}

// deficientGoldenRunID discovers the DEFICIENT-premium golden (gross
// 3,300/yr < the annualized basic Beta ⇒ the alt-min deficiency overlay
// fires), or pins it via AW_DEFICIENT_RUN_ID.
func deficientGoldenRunID(t *testing.T, conn clickhouse.Conn) uuid.UUID {
	return reserveRunIDByPremium(t, conn, "AW_DEFICIENT_RUN_ID", 275.0, "data/sample_runs/golden_deficient_run.json")
}

func reserveRunIDByPremium(t *testing.T, conn clickhouse.Conn, envPin string, monthlyPremium float64, configHint string) uuid.UUID {
	t.Helper()
	if pinned := os.Getenv(envPin); pinned != "" {
		rid, err := uuid.Parse(pinned)
		if err != nil {
			t.Fatalf("%s %q: %v", envPin, pinned, err)
		}
		return rid
	}
	var runIDStr string
	err := conn.QueryRow(context.Background(), fmt.Sprintf(`
		SELECT toString(b.run_id)
		FROM policy_reserve_breakdown b
		INNER JOIN policy_monthly_period p
			ON p.run_id = b.run_id AND p.policy_id = b.policy_id AND p.month = 1
		WHERE b.policy_id = '%s' AND b.basis_name = 'statutory_no_deficiency' AND b.component = 'alpha'
			AND abs(p.premium - %f) < 0.005
		ORDER BY b.insert_time DESC
		LIMIT 1
	`, goldenPolicyID, monthlyPremium)).Scan(&runIDStr)
	if err != nil || runIDStr == "" {
		t.Skipf("no reserve run with emitted intermediates at premium %.2f/month found — run %s first (GOLDEN.md)", monthlyPremium, configHint)
	}
	rid, err := uuid.Parse(runIDStr)
	if err != nil {
		t.Skipf("parse run_id %q: %v", runIDStr, err)
	}
	return rid
}

// maturityGoldenRunID selects the latest maturity golden (GOLDEN.md "Maturity
// golden": ul_maturity_demo, issue 65, 8,000/yr — 360 months, endows ≈ 21.6k
// at month 360). AW_MATURITY_RUN_ID pins one explicitly.
func maturityGoldenRunID(t *testing.T, conn clickhouse.Conn) uuid.UUID {
	t.Helper()
	if pinned := os.Getenv("AW_MATURITY_RUN_ID"); pinned != "" {
		rid, err := uuid.Parse(pinned)
		if err != nil {
			t.Fatalf("AW_MATURITY_RUN_ID %q: %v", pinned, err)
		}
		return rid
	}
	var runIDStr string
	err := conn.QueryRow(context.Background(), fmt.Sprintf(`
		SELECT toString(run_id)
		FROM policy_monthly_period
		WHERE policy_id = '%s'
		GROUP BY run_id
		HAVING count() = 360
		   AND maxIf(maturity_benefit, month = 360) BETWEEN 20000 AND 30000
		ORDER BY max(insert_time) DESC
		LIMIT 1
	`, goldenPolicyID)).Scan(&runIDStr)
	if err != nil || runIDStr == "" {
		t.Skip("no maturity golden run found in ClickHouse — run data/sample_runs/golden_maturity_run.json first (GOLDEN.md)")
	}
	rid, err := uuid.Parse(runIDStr)
	if err != nil {
		t.Fatalf("parse maturity run id %q: %v", runIDStr, err)
	}
	return rid
}

// TestMaturityGoldenWorkbookLegs — the workbook's maturity legs on a run that
// actually reaches maturity_age: the maturity_benefit column ties to the
// engine's endowment on the maturity cycle (and to 0 the month before), the
// Reserve sheet renders the terminal cross-check against the engine's last
// firing, and the GMF-Projection carries the maturity column.
func TestMaturityGoldenWorkbookLegs(t *testing.T) {
	conn := testConn(t)
	runID := maturityGoldenRunID(t, conn)
	cfg, periods, traces, f := buildReserveWorkbookFromConfig(t, conn, runID, "golden_maturity_run.json")
	if cfg.Reserve == nil || cfg.Reserve.TerminalNsl == nil {
		t.Fatalf("maturity golden must yield the terminal (T−1) reserve for the cross-check")
	}
	last := periods[len(periods)-1]
	if last.Month != 360 || last.MaturityBenefit <= 0 {
		t.Fatalf("expected month 360 to carry the endowment; got month %d maturity %.4f", last.Month, last.MaturityBenefit)
	}

	outPath := filepath.Join(t.TempDir(), "golden_maturity_workbook.xlsx")
	if keep := os.Getenv("AW_WORKBOOK_OUT"); keep != "" {
		outPath = keep
	}
	if err := f.SaveAs(outPath); err != nil {
		t.Fatalf("SaveAs: %v", err)
	}
	f, err := excelize.OpenFile(outPath)
	if err != nil {
		t.Fatalf("reopen: %v", err)
	}
	defer f.Close()

	reg := MVPRegistry()
	order, err := reg.TopoOrder()
	if err != nil {
		t.Fatal(err)
	}
	cols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cols[qid] = letter
	}
	recalc := func(qid string, m int) float64 {
		cell := cols[qid] + strconv.Itoa(projDataStart+m-1)
		calc, err := f.CalcCellValue(SheetProjection, cell, excelize.Options{RawCellValue: true})
		if err != nil {
			t.Fatalf("CalcCellValue %s (%s month %d): %v", cell, qid, m, err)
		}
		v, err := strconv.ParseFloat(calc, 64)
		if err != nil {
			t.Fatalf("%s month %d: %q not numeric", qid, m, calc)
		}
		return v
	}
	a, _ := AlignmentFor("maturity_benefit")
	for _, m := range []int{359, 360} {
		want, err := perContractValue(a, periods[m-1], traces)
		if err != nil {
			t.Fatal(err)
		}
		got := recalc("maturity_benefit", m)
		if math.Abs(got-want) > reg.GlobalTolerance {
			t.Errorf("maturity_benefit month %d: workbook %.4f vs engine %.4f", m, got, want)
		}
	}
	if recalc("maturity_benefit", 359) != 0 {
		t.Errorf("no endowment before the maturity cycle")
	}
	if recalc("maturity_benefit", 360) < 20_000 {
		t.Errorf("month 360 must carry the endowment; got %.4f", recalc("maturity_benefit", 360))
	}
	// Terminal convergence: V_T (per-contract EOM AV at T−1) equals the
	// engine's reported reserve at that firing — the CSV floor binds.
	vT := recalc("eom_av", 359)
	if math.Abs(vT-*cfg.Reserve.TerminalNsl) > reg.GlobalTolerance {
		t.Errorf("terminal value %.4f vs engine nsl(T−1) %.4f", vT, *cfg.Reserve.TerminalNsl)
	}
	// GMF-Projection carries the maturity column header.
	rows, err := f.GetRows(SheetVm20Projection)
	if err != nil {
		t.Fatal(err)
	}
	found := false
	for _, h := range rows[projHeaderRow-1] {
		if h == "maturity_vm20" {
			found = true
		}
	}
	if !found {
		t.Errorf("GMF-Projection must carry the maturity_vm20 column")
	}
	t.Logf("maturity golden %s: endowment %.4f at m360; V_T %.4f = nsl(T−1) %.4f", runID, recalc("maturity_benefit", 360), vT, *cfg.Reserve.TerminalNsl)

	// LibreOffice leg: the full tie-out + reserve / Model Reg / VM20 gates
	// on the recalculated file — the pure endowment is LIVE on the GMP
	// stack here (EndowPv ties pv_maturity_benefit), and the terminal
	// cross-check row is part of the Reserve sheet gate.
	if FindSoffice() == "" {
		t.Skip("soffice not installed — the maturity legs' recalc gate runs where LibreOffice is")
	}
	report, err := RunGate(reg, cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	if len(report.MissingCols) != 0 || len(report.ErrorCells) != 0 || len(report.Failures) != 0 {
		t.Fatalf("tie-out gate: missing %v, errors %v, failures %v", report.MissingCols, report.ErrorCells, report.Failures)
	}
	rp := report.Reserve
	if rp == nil || !rp.Pass() {
		t.Fatalf("reserve phase must pass on the maturity golden: %+v", rp)
	}
	t.Logf("LibreOffice gate: reserve %s (invariant %.6f at Beta %.4f, re-solve %.4f), model reg %s (GMP residual %.4f), vm20 %s",
		rp.SheetGate, rp.InvariantResidual, rp.EngineBeta, rp.ResolvedBeta, rp.ModelRegGate, rp.GmpResidualAtEngine, rp.Vm20Gate)
}

// buildReserveGoldenWorkbook loads config + reserve inputs from the live
// golden reserve run and builds the workbook.
func buildReserveGoldenWorkbook(t *testing.T, conn clickhouse.Conn, runID uuid.UUID) (*WorkbookConfig, []PeriodRow, TraceFields, *excelize.File) {
	return buildReserveWorkbookFromConfig(t, conn, runID, "golden_reserve_run.json")
}

func buildReserveWorkbookFromConfig(t *testing.T, conn clickhouse.Conn, runID uuid.UUID, configFile string) (*WorkbookConfig, []PeriodRow, TraceFields, *excelize.File) {
	t.Helper()
	ctx := context.Background()
	dataDir, _ := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, filepath.Join(dataDir, "sample_runs", configFile))
	if err != nil {
		t.Fatalf("LoadWorkbookConfig: %v", err)
	}
	periods, err := ReadMonthlyPeriods(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadMonthlyPeriods: %v", err)
	}
	traces, err := ReadTraceFields(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadTraceFields: %v", err)
	}
	// The basic chain: the hybrid at-issue Alpha/Beta construct
	// (ul_crvm_no_deficiency). The r-ratio, alt-min overlay and tabular
	// floor are the Model Reg chain's (ul_crvm_basic retired 2026-09-29).
	const basis = "statutory_no_deficiency"
	comps, err := ReadReserveComponents(ctx, conn, runID, goldenPolicyID, basis, uint32(DefaultValuationMonth))
	if err != nil {
		t.Fatalf("ReadReserveComponents: %v", err)
	}
	ri, err := LoadReserveInputs(dataDir, cfg, basis)
	if err != nil {
		t.Fatalf("LoadReserveInputs: %v", err)
	}
	ri.EngineAlpha = comps["alpha"]
	ri.EngineBeta = comps["beta"]
	ri.EngineExpAllowance = comps["expense_allowance"]
	ri.EngineComponents = comps
	if tm := cfg.SolveMonths() - 1; tm > 0 {
		if tc, err := ReadReserveComponents(ctx, conn, runID, goldenPolicyID, basis, uint32(tm)); err == nil {
			if nsl, ok := tc["nsl"]; ok {
				ri.TerminalNsl = &nsl
			}
		}
	}
	cfg.Reserve = ri
	t.Logf("engine components: alpha %.4f, beta %.4f, E %.4f, prospective %.4f, nsl %.4f",
		ri.EngineAlpha, ri.EngineBeta, ri.EngineExpAllowance, comps["prospective_reserve"], comps["nsl"])

	// ul-model-reg-gmf leg (PR-3): the golden runs carry the
	// statutory_model_reg basis from PR-2 onward.
	const modelRegBasis = "statutory_model_reg"
	mrComps, err := ReadReserveComponents(ctx, conn, runID, goldenPolicyID, modelRegBasis, uint32(DefaultValuationMonth))
	if err != nil {
		t.Fatalf("ReadReserveComponents(%s): %v", modelRegBasis, err)
	}
	if len(mrComps) == 0 {
		t.Skip("run predates the statutory_model_reg basis — re-run the golden reserve config")
	}
	mr, err := LoadModelRegInputs(dataDir, cfg, modelRegBasis, basis)
	if err != nil {
		t.Fatalf("LoadModelRegInputs: %v", err)
	}
	gmpModal, ok := mrComps["guaranteed_maturity_premium_modal"]
	if !ok {
		t.Fatalf("basis %s emitted no guaranteed_maturity_premium_modal component", modelRegBasis)
	}
	mr.GmpModal = gmpModal
	// xxx-axxx (REQ-420): every Gmp-gate basis emits the alt chain since
	// the re-pin; the AltMinGMP sheets seed from it.
	altGmpModal, ok := mrComps["alt_min_gmp_modal"]
	if !ok {
		t.Fatalf("basis %s emitted no alt_min_gmp_modal component — run predates the xxx-axxx re-pin (re-run the golden config)", modelRegBasis)
	}
	mr.AltMinGmpModal = altGmpModal
	mr.Components = mrComps
	ri.ModelReg = mr
	t.Logf("model reg: GMP modal %.10f (alt %.10f), GMF(v) %.4f, r %.6f, deficiency %v, nsl %.4f",
		gmpModal, altGmpModal, mrComps["guaranteed_maturity_fund"], mrComps["adequacy_ratio"],
		mrComps["deficiency_addition"], mrComps["nsl"])

	// VM-20 leg (PR-4): present when the run carries the vm20 trio —
	// xxx-axxx (T-441): the ULSG golden declares no vm20 bases, so the
	// leg is OPTIONAL (detected by the DR basis emitting components).
	const drBasis, srBasis, reportedBasis = "vm20_dr", "vm20_sr", "vm20_reported"
	drComps, err := ReadReserveComponents(ctx, conn, runID, goldenPolicyID, drBasis, uint32(DefaultValuationMonth))
	if err != nil && !strings.Contains(err.Error(), "has no rows") {
		t.Fatalf("ReadReserveComponents(%s): %v", drBasis, err)
	}
	if err == nil && len(drComps) > 0 {
		srComps, err := ReadReserveComponents(ctx, conn, runID, goldenPolicyID, srBasis, uint32(DefaultValuationMonth))
		if err != nil {
			t.Fatalf("ReadReserveComponents(%s): %v", srBasis, err)
		}
		repComps, err := ReadReserveComponents(ctx, conn, runID, goldenPolicyID, reportedBasis, uint32(DefaultValuationMonth))
		if err != nil {
			t.Fatalf("ReadReserveComponents(%s): %v", reportedBasis, err)
		}
		vm20, err := LoadVm20Inputs(dataDir, cfg, drBasis, srBasis, reportedBasis)
		if err != nil {
			t.Fatalf("LoadVm20Inputs: %v", err)
		}
		vm20.DrComponents = drComps
		vm20.SrComponents = srComps
		vm20.ReportedComponents = repComps
		if len(vm20.ScenarioNsls()) == 0 {
			t.Skip("run predates the T-233 scenario emission — re-run the golden reserve config")
		}
		ri.Vm20 = vm20
		t.Logf("vm20: DR prospective %.4f, NPR %.4f, %d scenario NSLs, reported %.4f",
			drComps["prospective_reserve"], drComps["floor_2"], len(vm20.ScenarioNsls()), repComps["selected"])
	} else {
		t.Log("no vm20 components on this run — vm20 leg skipped (ULSG golden)")
	}

	start := time.Now()
	f, err := BuildWorkbook(MVPRegistry(), cfg, periods, traces, Provenance{
		RunID: runID, PolicyID: goldenPolicyID, Commit: "reserve-golden", Generated: time.Now().UTC(),
	})
	if err != nil {
		t.Fatalf("BuildWorkbook: %v", err)
	}
	t.Logf("reserve workbook built in %s (NFR-201)", time.Since(start))
	return cfg, periods, traces, f
}

// workbook-reserve-validation PR-2 end-to-end (T-220..T-224 verifies on the
// golden reserve run): the reserve workbook builds from live readers, the
// commutation chain reproduces the engine's Alpha/Beta/E through the
// LibreOffice recalc, the at-issue invariant holds at the engine Beta, the
// demonstration-month NSL chain ties to the breakdown components, and the
// SolveSpec Beta re-solve matches the engine within DEC-206.
func TestReserveWorkbookGoldenEndToEnd(t *testing.T) {
	conn := testConn(t)
	runID := reserveGoldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed — the reserve verification runs on the LibreOffice recalc")
	}

	cfg, periods, traces, f := buildReserveGoldenWorkbook(t, conn, runID)
	outPath := filepath.Join(t.TempDir(), "golden_reserve_workbook.xlsx")
	if keep := os.Getenv("AW_WORKBOOK_OUT"); keep != "" {
		outPath = keep
	}
	if err := f.SaveAs(outPath); err != nil {
		t.Fatalf("SaveAs: %v", err)
	}

	gateStart := time.Now()
	report, err := RunGate(MVPRegistry(), cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	t.Logf("gate incl. reserve phase: %s", time.Since(gateStart))
	if !report.Pass() {
		t.Fatalf("gate failed on the reserve golden:\n%s", report.String())
	}
	rp := report.Reserve
	if rp == nil {
		t.Fatal("gate ran without the reserve phase on a reserve workbook")
	}
	if !rp.InvariantPass {
		t.Errorf("at-issue invariant residual = %.6f at the engine Beta, want |r| <= %.2f", rp.InvariantResidual, rp.InvariantTol)
	}
	if rp.SheetGate != "PASS" {
		t.Errorf("Reserve sheet gate = %q after LibreOffice recalc", rp.SheetGate)
	}
	if !rp.BetaPass {
		t.Errorf("Beta re-solve %.4f vs engine %.4f: |delta| = %.4f > 0.02 (DEC-206)", rp.ResolvedBeta, rp.EngineBeta, rp.BetaDelta)
	}
	t.Logf("reserve gate: invariant %.6f; sheet %s; Beta re-solve %.4f (engine %.4f, |Δ| %.4f)",
		rp.InvariantResidual, rp.SheetGate, rp.ResolvedBeta, rp.EngineBeta, rp.BetaDelta)

	// ul-model-reg-gmf leg (PR-3, T-332): the Model Reg sheet gate + the
	// GMP residual/minimality/NoSnap-re-solve checks.
	if rp.ModelRegGate != "PASS" {
		t.Errorf("Model Reg sheet gate = %q after LibreOffice recalc", rp.ModelRegGate)
	}
	if !rp.GmpResidualPass || !rp.GmpMinimalityPass || !rp.GmpPass {
		t.Errorf("GMP gate: residual %.4f (want ≥ 0), minimality %.4f (want < 0), re-solve %.10f vs engine %.10f (rel Δ %.2e, want ≤ 1e-6)",
			rp.GmpResidualAtEngine, rp.GmpResidualAtPMinus, rp.GmpResolved, rp.GmpEngine, rp.GmpRelDelta)
	}
	t.Logf("model reg gate: sheet %s; GMP residual %.4f at engine %.10f; minimality %.4f at −$0.01; NoSnap re-solve %.10f (rel Δ %.2e)",
		rp.ModelRegGate, rp.GmpResidualAtEngine, rp.GmpEngine, rp.GmpResidualAtPMinus, rp.GmpResolved, rp.GmpRelDelta)

	conv, err := excelize.OpenFile(report.RecalcedPath)
	if err != nil {
		t.Fatalf("open recalced: %v", err)
	}
	defer conv.Close()
	named := func(name string) float64 {
		t.Helper()
		v, err := readNamedFloat(conv, name)
		if err != nil {
			t.Fatalf("recalced %s: %v", name, err)
		}
		return v
	}

	// VM-20 leg (PR-4): the sheet gate covers the NPR/DR/SR/reported ties;
	// spot-read the recalced values for the log + explicit assertions.
	if rp.Vm20Gate != "PASS" {
		t.Errorf("VM20 sheet gate = %q after LibreOffice recalc", rp.Vm20Gate)
	}
	dr := named("Vm20Dr")
	if engineDr := cfg.Reserve.Vm20.DrComponents["prospective_reserve"]; dr < engineDr-0.01 || dr > engineDr+0.01 {
		t.Errorf("live DR prospective %.4f vs engine %.4f (CFM transcription off)", dr, engineDr)
	}
	npr := named("Vm20Npr")
	if engineNpr := cfg.Reserve.Vm20.DrComponents["floor_2"]; npr < engineNpr-0.01 || npr > engineNpr+0.01 {
		t.Errorf("live NPR %.4f vs engine %.4f (prescribed chain off)", npr, engineNpr)
	}
	t.Logf("vm20 live: NPR %.4f, DR %.4f, SR(CTE) %.4f, reported %.4f",
		npr, dr, named("Vm20Sr"), named("Vm20Reported"))
}

// Deficient-premium golden: gross 3,300/yr (275/month) < the annualized
// Beta (~292.63/month). Under the retired ul_crvm_basic actual-gross gate
// the alt-min deficiency fired here; the Model Reg gate compares the GMP
// (381.80/month), not what the policyholder pays, so it stays CLOSED
// (DEC-303 — the gate is state-independent). The ULSG golden carries the
// fired state.
func TestDeficientGoldenDeficiencyTies(t *testing.T) {
	conn := testConn(t)
	runID := deficientGoldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed")
	}

	cfg, periods, traces, f := buildReserveWorkbookFromConfig(t, conn, runID, "golden_deficient_run.json")
	mr := cfg.Reserve.ModelReg
	if mr == nil {
		t.Fatal("deficient golden carries no Model Reg basis")
	}
	if cfg.AnnualPremium/12 >= cfg.Reserve.EngineBeta {
		t.Fatalf("deficient golden premium %.2f/mo must sit below Beta %.4f/mo", cfg.AnnualPremium/12, cfg.Reserve.EngineBeta)
	}
	if mr.GateFired() {
		t.Errorf("Model Reg gate fired on the deficient golden (deficiency %.4f) — it compares the GMP, not the gross",
			mr.Components["deficiency_addition"])
	}

	outPath := filepath.Join(t.TempDir(), "deficient_reserve_workbook.xlsx")
	if err := f.SaveAs(outPath); err != nil {
		t.Fatalf("SaveAs: %v", err)
	}
	report, err := RunGate(MVPRegistry(), cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	if !report.Pass() {
		t.Fatalf("gate failed on the deficient golden:\n%s", report.String())
	}

	t.Logf("deficient golden: gross %.2f/mo < Beta %.4f/mo; Model Reg gate closed (GMP %.4f/yr)",
		cfg.AnnualPremium/12, cfg.Reserve.EngineBeta, mr.Components["guaranteed_maturity_premium_annualized"])
}

// T-224 sabotage: with the Beta input perturbed +$5 the invariant fails and
// the gate names the reserve checks.
func TestReserveGateCatchesPerturbedBeta(t *testing.T) {
	conn := testConn(t)
	runID := reserveGoldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed")
	}

	cfg, periods, traces, f := buildReserveGoldenWorkbook(t, conn, runID)
	// The sabotage: the engine-Beta input cell five dollars high.
	sheet, cell, err := definedNameCell(f, "CrvmBetaInput")
	if err != nil {
		t.Fatal(err)
	}
	if err := f.SetCellFloat(sheet, cell, cfg.Reserve.EngineBeta+5.0, -1, 64); err != nil {
		t.Fatal(err)
	}
	outPath := filepath.Join(t.TempDir(), "reserve_sabotaged.xlsx")
	if err := f.SaveAs(outPath); err != nil {
		t.Fatal(err)
	}

	report, err := RunGate(MVPRegistry(), cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	if report.Pass() {
		t.Fatal("gate passed a workbook whose Beta input was perturbed +$5")
	}
	if report.Reserve == nil || report.Reserve.InvariantPass {
		t.Errorf("invariant passed at engine Beta + 5: %+v", report.Reserve)
	}
	if out := report.String(); !strings.Contains(out, "reserve invariant") {
		t.Errorf("gate report does not name the reserve invariant:\n%s", out)
	}
}

// ── xxx-axxx (T-441): the ULSG firing-gate golden ──────────────────────

// ulsgGoldenRunID discovers the ULSG firing-gate golden (gross 4,800/yr =
// 400/month on ulsg_reserve_demo), or pins it via AW_ULSG_RUN_ID.
func ulsgGoldenRunID(t *testing.T, conn clickhouse.Conn) uuid.UUID {
	return reserveRunIDByPremium(t, conn, "AW_ULSG_RUN_ID", 400.0, "data/sample_runs/golden_ulsg_run.json")
}

// The FIRED Model Reg gate, end-to-end: the ULSG workbook builds from live
// readers (no vm20 leg), the shadow floors and the LIVE deficiency formula
// tie through the LibreOffice recalc, and the gate's alt-GMP triple
// (residual / minimality / NoSnap re-solve) verifies the REQ-304 alt chain
// that carries the addition. The DEC-305 trap is retired: a fired gate is
// a VERIFIED state.
func TestUlsgFiredGoldenEndToEnd(t *testing.T) {
	conn := testConn(t)
	runID := ulsgGoldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed")
	}

	cfg, periods, traces, f := buildReserveWorkbookFromConfig(t, conn, runID, "golden_ulsg_run.json")
	if cfg.Reserve.Vm20 != nil {
		t.Fatal("ULSG golden built a vm20 leg — the run declares no vm20 bases")
	}
	mr := cfg.Reserve.ModelReg
	if mr == nil || !mr.GateFired() {
		t.Fatalf("ULSG golden must carry a FIRED gate (deficiency_addition > 0); got %+v", mr)
	}
	if mr.ShadowFloorPath == "" {
		t.Fatal("ULSG golden must carry the §8D shadow floor on its Model Reg basis")
	}
	engineDef := mr.Components["deficiency_addition"]
	t.Logf("engine deficiency_addition at m%d: %.4f (GMP %.4f/yr vs Beta %.4f/mo × 12)",
		cfg.Reserve.ValuationMonth, engineDef, mr.Components["guaranteed_maturity_premium_annualized"],
		mr.Components["beta"])

	outPath := filepath.Join(t.TempDir(), "ulsg_fired_workbook.xlsx")
	if keep := os.Getenv("AW_WORKBOOK_OUT"); keep != "" {
		outPath = keep
	}
	if err := f.SaveAs(outPath); err != nil {
		t.Fatalf("SaveAs: %v", err)
	}

	gateStart := time.Now()
	report, err := RunGate(MVPRegistry(), cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	t.Logf("gate incl. fired alt-GMP triple: %s (T-441 wall-time record)", time.Since(gateStart))
	if !report.Pass() {
		t.Fatalf("gate failed on the ULSG fired golden:\n%s", report.String())
	}
	rp := report.Reserve
	if rp.ModelRegGate != "PASS" {
		t.Errorf("Model Reg sheet gate = %q — the FIRED deficiency row must TIE, not fail", rp.ModelRegGate)
	}
	if !rp.AltGateFired {
		t.Fatal("gate did not detect the fired state (AltGateFired = false)")
	}
	if !rp.AltGmpResidualPass || !rp.AltGmpMinimalityPass || !rp.AltGmpPass {
		t.Errorf("alt-GMP triple: residual %.4f (want ≥ 0), minimality %.4f (want < 0), re-solve %.10f vs engine %.10f (rel Δ %.2e, want ≤ 1e-6)",
			rp.AltGmpResidualAtEngine, rp.AltGmpResidualAtPMinus, rp.AltGmpResolved, rp.AltGmpEngine, rp.AltGmpRelDelta)
	}
	t.Logf("alt-GMP triple: residual %.4f at engine %.10f; minimality %.4f at −$0.01; NoSnap re-solve %.10f (rel Δ %.2e)",
		rp.AltGmpResidualAtEngine, rp.AltGmpEngine, rp.AltGmpResidualAtPMinus, rp.AltGmpResolved, rp.AltGmpRelDelta)

	// The recalced deficiency row ties the engine's positive addition, and
	// its arithmetic decomposes as max(0, alt − basic) — resolved via the
	// defined names (the sheet is cursor-laid; fixed addresses are out).
	conv, err := excelize.OpenFile(report.RecalcedPath)
	if err != nil {
		t.Fatalf("open recalced: %v", err)
	}
	defer conv.Close()
	named := func(name string) float64 {
		t.Helper()
		v, err := readNamedFloat(conv, name)
		if err != nil {
			t.Fatalf("recalced %s: %v", name, err)
		}
		return v
	}
	altCrvm := named("AltMinGmpCrvm")
	basicCrvm := named("ModelRegCrvm")
	_, altCrvmCell, err := definedNameCell(conv, "AltMinGmpCrvm")
	if err != nil {
		t.Fatal(err)
	}
	var altCrvmRow int
	if _, err := fmt.Sscanf(altCrvmCell, "B%d", &altCrvmRow); err != nil {
		t.Fatal(err)
	}
	raw, _ := conv.GetCellValue(SheetReserveDemo, fmt.Sprintf("B%d", altCrvmRow+1), excelize.Options{RawCellValue: true})
	liveDef, err := strconv.ParseFloat(raw, 64)
	if err != nil {
		t.Fatalf("recalced deficiency row = %q, not numeric (a #N/A here would be the retired trap)", raw)
	}
	if d := liveDef - engineDef; d > 0.01 || d < -0.01 {
		t.Errorf("FIRED deficiency: live %.4f vs engine %.4f (|Δ| > $0.01)", liveDef, engineDef)
	}
	if want := altCrvm - basicCrvm; liveDef-want > 0.01 || want-liveDef > 0.01 {
		t.Errorf("deficiency %.4f ≠ alt crvm %.4f − basic crvm %.4f", liveDef, altCrvm, basicCrvm)
	}
	t.Logf("FIRED deficiency tie: live %.4f vs engine %.4f (alt crvm %.4f, basic crvm %.4f)",
		liveDef, engineDef, altCrvm, basicCrvm)
}

// T-440 sabotage: with the AltMinGmpModal input perturbed +$5 on the FIRED
// golden, the alt-GMP minimality and re-solve legs must FAIL by name (the
// basic GMP legs are untouched).
func TestModelRegGateCatchesPerturbedAltGmp(t *testing.T) {
	conn := testConn(t)
	runID := ulsgGoldenRunID(t, conn)
	if FindSoffice() == "" {
		t.Skip("soffice not installed")
	}

	cfg, periods, traces, f := buildReserveWorkbookFromConfig(t, conn, runID, "golden_ulsg_run.json")
	mr := cfg.Reserve.ModelReg
	mr.AltMinGmpModal += 5.0 // the sabotage: gate config AND sheet input
	sheet, cell, err := definedNameCell(f, "AltMinGmpModal")
	if err != nil {
		t.Fatal(err)
	}
	if err := f.SetCellFloat(sheet, cell, mr.AltMinGmpModal, -1, 64); err != nil {
		t.Fatal(err)
	}
	outPath := filepath.Join(t.TempDir(), "ulsg_alt_sabotaged.xlsx")
	if err := f.SaveAs(outPath); err != nil {
		t.Fatal(err)
	}

	report, err := RunGate(MVPRegistry(), cfg, periods, traces, outPath, GateOptions{Sampled: true})
	if err != nil {
		t.Fatalf("RunGate: %v", err)
	}
	if report.Pass() {
		t.Fatal("gate passed a workbook whose AltMinGmpModal was perturbed +$5")
	}
	rp := report.Reserve
	if rp.AltGmpMinimalityPass {
		t.Errorf("alt minimality passed at engine+5: residual at P−0.01 = %.4f", rp.AltGmpResidualAtPMinus)
	}
	if rp.AltGmpPass {
		t.Errorf("alt re-solve comparison passed: %.10f vs perturbed %.10f", rp.AltGmpResolved, rp.AltGmpEngine)
	}
	out := report.String()
	for _, want := range []string{"alt-gmp minimality", "alt-gmp re-solve"} {
		if !strings.Contains(out, want) {
			t.Errorf("gate report does not name %q:\n%s", want, out)
		}
	}
}
