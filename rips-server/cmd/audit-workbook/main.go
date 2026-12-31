// audit-workbook generates the offline Excel audit workbook for one audited
// policy of a completed RIPS run (spec/audit-workbook).
//
// Usage:
//
//	audit-workbook -run <run-uuid> [-policy 1] [-run-config <data-dir>/sample_runs/golden_audit_run.json] \
//	    [-data-dir <dir|RIPS_DATA_DIR>] [-out output/audit_workbook_<run>.xlsx]
//
// ClickHouse connection comes from the standard env vars (CLICKHOUSE_URL,
// CLICKHOUSE_DATABASE, CLICKHOUSE_USERNAME, CLICKHOUSE_PASSWORD — the same
// ones the engine and rips-server use; `set -a && . ./.env` loads them).
//
// The run must have been executed with audit.sample_rate covering the policy
// and audit.capture_calculation_trace=true — a missing trace is a hard error
// (REQ-021), not a degraded workbook.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/auditworkbook"
	"github.com/rips-rs/rips/rips-server/internal/config"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "audit-workbook: %v\n", err)
		os.Exit(1)
	}
}

func run() error {
	var (
		runIDStr  = flag.String("run", "", "run UUID (required)")
		policyID  = flag.String("policy", "1", "policy id within the run")
		runConfig = flag.String("run-config", "", "engine run-config JSON the run was executed with (default <data-dir>/sample_runs/golden_audit_run.json)")
		dataDir   = flag.String("data-dir", config.EnvOrDefault("RIPS_DATA_DIR", "data"), "engine data directory (or RIPS_DATA_DIR)")
		outPath   = flag.String("out", "", "output .xlsx path (default output/audit_workbook_<run>.xlsx)")
		gate      = flag.Bool("gate", false, "run the tie-out gate (headless LibreOffice recalc + per-quantity diff) after building; non-zero exit on FAIL")
		solve     = flag.Bool("solve", false, "require the run to carry a solved_endowment_premium trace record (hard error when absent); Solve sheets are added automatically whenever the record exists")
		reserve   = flag.Bool("reserve", false, "require the run to carry reserve breakdown rows (hard error when absent); Reserve sheets are added automatically whenever the rows exist")
		sampled   = flag.Bool("sampled", false, "gate only: restrict the diff to the ~25-period CI sample instead of all months")
		soffice   = flag.String("soffice", "", "gate only: LibreOffice binary path (default: auto-discover)")
	)
	flag.Parse()
	if *runIDStr == "" {
		flag.Usage()
		return fmt.Errorf("-run is required")
	}
	runID, err := uuid.Parse(*runIDStr)
	if err != nil {
		return fmt.Errorf("parse -run: %w", err)
	}
	if *runConfig == "" {
		*runConfig = filepath.Join(*dataDir, "sample_runs", "golden_audit_run.json")
	}
	if *outPath == "" {
		*outPath = fmt.Sprintf("output/audit_workbook_%s.xlsx", runID)
	}

	cfg, err := auditworkbook.LoadWorkbookConfig(*dataDir, *runConfig)
	if err != nil {
		return err
	}

	chClient, err := openClickhouse()
	if err != nil {
		return err
	}
	defer chClient.Close()
	conn := chClient.Conn()

	ctx := context.Background()
	periods, err := auditworkbook.ReadMonthlyPeriods(ctx, conn, runID, *policyID)
	if err != nil {
		return err
	}
	traces, err := auditworkbook.ReadTraceFields(ctx, conn, runID, *policyID)
	if err != nil {
		return err
	}
	commit, err := auditworkbook.ReadTraceEngineVersion(ctx, conn, runID)
	if err != nil {
		return err
	}

	// workbook-reserve-validation: a run whose breakdown carries the reserve
	// basis gets the Reserve + Commutation + Guar-Projection sheets
	// (-reserve forces the attempt; absent the flag, a run without the rows
	// simply skips the reserve sheets). The basic chain demonstrates the
	// hybrid at-issue Alpha/Beta construct (ul_crvm_no_deficiency); the
	// flexible-UL CRVM is the Model Reg basis below. The ul_crvm_basic
	// "statutory" basis this keyed on until 2026-09-29 was retired.
	const reserveBasis = "statutory_no_deficiency"
	if comps, err := auditworkbook.ReadReserveComponents(ctx, conn, runID, *policyID, reserveBasis, uint32(auditworkbook.DefaultValuationMonth)); err == nil {
		ri, err := auditworkbook.LoadReserveInputs(*dataDir, cfg, reserveBasis)
		if err != nil {
			return err
		}
		for _, missing := range []string{"alpha", "beta", "expense_allowance"} {
			if _, ok := comps[missing]; !ok {
				return fmt.Errorf("reserve components for basis %s lack %q — the run predates the T-210 emission; re-run the golden reserve config", reserveBasis, missing)
			}
		}
		ri.EngineAlpha = comps["alpha"]
		ri.EngineBeta = comps["beta"]
		ri.EngineExpAllowance = comps["expense_allowance"]
		ri.EngineComponents = comps
		// Terminal cross-check (FR-5): the reserve at the last firing before
		// maturity, when the run reached it.
		if tm := cfg.SolveMonths() - 1; tm > 0 {
			tc, tcErr := auditworkbook.ReadReserveComponents(ctx, conn, runID, *policyID, reserveBasis, uint32(tm))
			if tcErr == nil {
				if nsl, ok := tc["nsl"]; ok {
					ri.TerminalNsl = &nsl
				}
			} else if !errors.Is(tcErr, auditworkbook.ErrNotFound) {
				return fmt.Errorf("terminal reserve components (month %d): %w", tm, tcErr)
			}
		}
		// ul-model-reg-gmf leg: present when the run carries the
		// statutory_model_reg basis with its GMP emissions (every golden since
		// PR-2). Wired here for the first time — the integration tests built
		// the GMP sheets, the CLI-driven gate legs never did, so the Model Reg
		// stack (where the pure endowment is live) was outside the script's
		// LibreOffice gate.
		const modelRegBasis = "statutory_model_reg"
		mrComps, mrErr := auditworkbook.ReadReserveComponents(ctx, conn, runID, *policyID, modelRegBasis, uint32(auditworkbook.DefaultValuationMonth))
		if mrErr == nil {
			gmpModal, okG := mrComps["guaranteed_maturity_premium_modal"]
			altGmpModal, okA := mrComps["alt_min_gmp_modal"]
			if okG && okA {
				mr, err := auditworkbook.LoadModelRegInputs(*dataDir, cfg, modelRegBasis, reserveBasis)
				if err != nil {
					return fmt.Errorf("model reg inputs: %w", err)
				}
				mr.GmpModal = gmpModal
				mr.AltMinGmpModal = altGmpModal
				mr.Components = mrComps
				ri.ModelReg = mr
				fmt.Printf("model reg basis detected: GMP modal %.10f — adding GMP-Projection / GMP-Commutation sheets\n", gmpModal)
			}
		} else if !errors.Is(mrErr, auditworkbook.ErrNotFound) {
			return fmt.Errorf("model reg components: %w", mrErr)
		}
		cfg.Reserve = ri
		fmt.Printf("reserve run detected: basis %s (Alpha %.4f, Beta %.4f, E %.4f) — adding Reserve sheets\n",
			reserveBasis, ri.EngineAlpha, ri.EngineBeta, ri.EngineExpAllowance)

		// VM-20 leg (PR-4): present when the run also carries the vm20
		// bases (absent rows simply skip the VM20 + NPR sheets).
		const drBasis, srBasis, reportedBasis = "vm20_dr", "vm20_sr", "vm20_reported"
		drComps, drErr := auditworkbook.ReadReserveComponents(ctx, conn, runID, *policyID, drBasis, uint32(auditworkbook.DefaultValuationMonth))
		if drErr == nil {
			srComps, err := auditworkbook.ReadReserveComponents(ctx, conn, runID, *policyID, srBasis, uint32(auditworkbook.DefaultValuationMonth))
			if err != nil {
				return fmt.Errorf("vm20: %s components: %w", srBasis, err)
			}
			repComps, err := auditworkbook.ReadReserveComponents(ctx, conn, runID, *policyID, reportedBasis, uint32(auditworkbook.DefaultValuationMonth))
			if err != nil {
				return fmt.Errorf("vm20: %s components: %w", reportedBasis, err)
			}
			v, err := auditworkbook.LoadVm20Inputs(*dataDir, cfg, drBasis, srBasis, reportedBasis)
			if err != nil {
				return err
			}
			v.DrComponents = drComps
			v.SrComponents = srComps
			v.ReportedComponents = repComps
			ri.Vm20 = v
			fmt.Printf("vm20 bases detected: adding VM20 + NPR-Commutation sheets (%d scenario NSLs)\n", len(v.ScenarioNsls()))
		} else if !errors.Is(drErr, auditworkbook.ErrNotFound) {
			return fmt.Errorf("vm20: %s components: %w", drBasis, drErr)
		}
	} else if *reserve || !errors.Is(err, auditworkbook.ErrNotFound) {
		return err
	}

	// workbook-solve-for: a run that emitted a solved endowment premium gets
	// the Solve + Solve-Projection sheets (-solve forces the attempt; absent
	// the flag, a run without the record simply builds the 4-sheet workbook).
	if solved, err := auditworkbook.ReadSolvedEndowmentPremium(ctx, conn, runID, *policyID); err == nil {
		cfg.Solve = &auditworkbook.SolveInputs{SolvedPremium: solved}
		// A solve run states zero premium (premium_factor = 0) and marches at
		// the solved value — the run-horizon Projection sheet must too, or
		// the premium/AV tie-out compares against a zero-premium projection.
		if cfg.AnnualPremium == 0 {
			cfg.AnnualPremium = solved
		}
		fmt.Printf("solve run detected: engine solved endowment premium %.2f — adding Solve sheets\n", solved)
	} else if *solve || !errors.Is(err, auditworkbook.ErrNotFound) {
		return err
	}

	f, err := auditworkbook.BuildWorkbook(auditworkbook.MVPRegistry(), cfg, periods, traces, auditworkbook.Provenance{
		RunID:     runID,
		PolicyID:  *policyID,
		Commit:    commit,
		Generated: time.Now().UTC(),
	})
	if err != nil {
		return err
	}
	if err := f.SaveAs(*outPath); err != nil {
		return fmt.Errorf("save %s: %w", *outPath, err)
	}
	fmt.Printf("wrote %s (%d months, policy %s, engine %s)\n", *outPath, len(periods), *policyID, commit)

	if *gate {
		report, err := auditworkbook.RunGate(auditworkbook.MVPRegistry(), cfg, periods, traces, *outPath,
			auditworkbook.GateOptions{Sampled: *sampled, Soffice: *soffice})
		if err != nil {
			return fmt.Errorf("gate: %w", err)
		}
		fmt.Println(report.String())
		if !report.Pass() {
			return fmt.Errorf("tie-out gate failed")
		}
	}
	return nil
}

func openClickhouse() (*ledger.CHClient, error) {
	chURL := os.Getenv("CLICKHOUSE_URL")
	if chURL == "" {
		return nil, fmt.Errorf("CLICKHOUSE_URL not set (load .env: set -a && . ./.env)")
	}
	return ledger.NewCHClient(ledger.CHConfig{
		URL:        chURL,
		Database:   config.EnvOrDefault("CLICKHOUSE_DATABASE", "projections"),
		Username:   os.Getenv("CLICKHOUSE_USERNAME"),
		Password:   os.Getenv("CLICKHOUSE_PASSWORD"),
		NativePort: config.EnvIntOrDefault("CLICKHOUSE_NATIVE_PORT", 9000),
	})
}
