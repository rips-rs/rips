package auditworkbook

// workbook.go — PR-3 orchestrator: assembles the four-sheet audit workbook
// (README, Assumptions, Projection, Tie-Out) from the registry (PR-1), the
// config reader (T-010), and the engine output readers (T-011/T-012).
//
// Design (spec/audit-workbook/design.md §6): named ranges are workbook-level
// and point at Assumptions cells; the Projection sheet carries one live
// formula column per registry quantity; the Tie-Out sheet embeds the
// engine-emitted per-contract values as data next to cross-sheet links into
// the Projection sheet. Sheet protection is applied without a password — it
// signals input vs formula cells, it is not security.
//
// The trace-capture provenance stamp (T-025 / DEC-6) is the LAST write before
// the file is handed back, and BuildWorkbook is only reachable with a
// non-empty NAR map — i.e. after the T-012 trace reader succeeded — so there
// is no code path that produces a workbook without the stamp.

import (
	"fmt"
	"time"

	"github.com/google/uuid"
	"github.com/xuri/excelize/v2"
)

// Sheet names, in workbook order (README must be first — T-022; the Solve
// sheet sits 5th, after Tie-Out, with its maturity-horizon Solve-Projection
// detail behind it — workbook-solve-for T-122; both present only on
// SolveToMaturity runs).
const (
	SheetReadme          = "README"
	SheetAssumptions     = "Assumptions"
	SheetProjection      = "Projection"
	SheetTieOut          = "Tie-Out"
	SheetSolve           = "Solve"
	SheetSolveProjection = "Solve-Projection"
	// workbook-reserve-validation (present only on reserve runs): the
	// Reserve demonstration, with its Commutation and Guar-Projection
	// detail sheets behind it.
	SheetReserveDemo    = "Reserve"
	SheetCommutation    = "Commutation"
	SheetGuarProjection = "Guar-Projection"
	// VM-20 leg (PR-4; present only when the run carries vm20 bases): the
	// DR reprojection and its cash-flow walk, the NPR stack, the VM20 sheet.
	SheetVm20Projection = "VM20-Projection"
	SheetVm20           = "VM20"
	SheetNprCommutation = "NPR-Commutation"
	// ul-model-reg-gmf leg (PR-3; present only when the run carries the
	// statutory_model_reg basis): the GMP-funded at-issue track and its
	// own commutation stack (DEC-304 — "reserves computed on the GMFs").
	SheetGmpProjection  = "GMP-Projection"
	SheetGmpCommutation = "GMP-Commutation"
	// xxx-axxx leg (T-431; alongside the GMP sheets): the ALT-MIN chain's
	// own GMP-funded track and commutation stack — the REQ-304 recursion
	// rendered live (GMP_alt funds the track; alt-min mortality/discount
	// drive the stack). Structural twin on closed-gate goldens; the
	// fired-gate ULSG golden ties the live deficiency formula through it.
	SheetAltMinGmpProjection  = "AltMinGMP-Projection"
	SheetAltMinGmpCommutation = "AltMinGMP-Commutation"
)

// Provenance identifies the engine run the workbook is built from. Commit is
// the engine build (the `engine_version` recorded on the run's trace rows).
type Provenance struct {
	RunID     uuid.UUID
	PolicyID  string
	Commit    string
	Generated time.Time
}

// styles carries the style IDs shared across sheet builders.
type styles struct {
	title       int // bold title text
	label       int // locked plain label
	inputBlue   int // unlocked input: blue
	inputKey    int // unlocked input: blue on yellow (face, credited rate, tolerance)
	tableHeader int // bold column header
	// formula styles are built per number format by the projection builder
}

func newStyles(f *excelize.File) (*styles, error) {
	s := &styles{}
	var err error
	if s.title, err = f.NewStyle(&excelize.Style{Font: &excelize.Font{Bold: true, Size: 13}}); err != nil {
		return nil, err
	}
	if s.label, err = f.NewStyle(&excelize.Style{Protection: &excelize.Protection{Locked: true}}); err != nil {
		return nil, err
	}
	if s.inputBlue, err = f.NewStyle(&excelize.Style{
		Font:       &excelize.Font{Color: "0000CC"},
		Protection: &excelize.Protection{Locked: false},
	}); err != nil {
		return nil, err
	}
	if s.inputKey, err = f.NewStyle(&excelize.Style{
		Font:       &excelize.Font{Color: "0000CC"},
		Fill:       excelize.Fill{Type: "pattern", Pattern: 1, Color: []string{"FFF2AB"}},
		Protection: &excelize.Protection{Locked: false},
	}); err != nil {
		return nil, err
	}
	if s.tableHeader, err = f.NewStyle(&excelize.Style{Font: &excelize.Font{Bold: true}}); err != nil {
		return nil, err
	}
	return s, nil
}

// protectSignalOnly applies passwordless sheet protection (input-vs-formula
// signalling, not security).
func protectSignalOnly(f *excelize.File, sheet string) error {
	return f.ProtectSheet(sheet, &excelize.SheetProtectionOptions{
		SelectLockedCells:   true,
		SelectUnlockedCells: true,
	})
}

// BuildWorkbook assembles the audit workbook for one policy. periods must be
// the full 1..N month set from ReadMonthlyPeriods; traces must cover the same
// months for every SourceTrace tie-out column (from ReadTraceFields — its
// presence IS the trace-capture precondition). When cfg.Solve is set, the
// Solve and Solve-Projection sheets are added (workbook-solve-for).
func BuildWorkbook(reg *Registry, cfg *WorkbookConfig, periods []PeriodRow, traces TraceFields, prov Provenance) (*excelize.File, error) {
	if err := reg.Validate(); err != nil {
		return nil, fmt.Errorf("build workbook: registry: %w", err)
	}
	if err := reg.CheckAlignment(); err != nil {
		return nil, fmt.Errorf("build workbook: alignment: %w", err)
	}
	n := cfg.ProjectionMonths
	if len(periods) != n {
		return nil, fmt.Errorf("build workbook: got %d period rows, want %d", len(periods), n)
	}
	for _, spec := range traceFieldSpecs {
		vals := traces[spec.Field]
		for m := 1; m <= n; m++ {
			if _, ok := vals[uint32(m)]; !ok {
				return nil, fmt.Errorf("build workbook: trace field %s missing for month %d — trace capture incomplete", spec.Field, m)
			}
		}
	}

	f := excelize.NewFile()
	if err := f.SetSheetName("Sheet1", SheetReadme); err != nil {
		return nil, err
	}
	sheets := []string{SheetAssumptions, SheetProjection, SheetTieOut}
	if cfg.Solve != nil {
		sheets = append(sheets, SheetSolve, SheetSolveProjection)
	}
	if cfg.Reserve != nil {
		sheets = append(sheets, SheetReserveDemo, SheetCommutation, SheetGuarProjection)
		if cfg.Reserve.Vm20 != nil {
			sheets = append(sheets, SheetVm20Projection, SheetVm20, SheetNprCommutation)
		}
		if cfg.Reserve.ModelReg != nil {
			sheets = append(sheets, SheetGmpProjection, SheetGmpCommutation,
				SheetAltMinGmpProjection, SheetAltMinGmpCommutation)
		}
	}
	for _, sheet := range sheets {
		if _, err := f.NewSheet(sheet); err != nil {
			return nil, err
		}
	}
	st, err := newStyles(f)
	if err != nil {
		return nil, err
	}

	if err := buildAssumptionsSheet(f, st, reg, cfg); err != nil {
		return nil, fmt.Errorf("build workbook: assumptions: %w", err)
	}
	cols, err := buildProjectionSheet(f, st, reg, cfg, prov)
	if err != nil {
		return nil, fmt.Errorf("build workbook: projection: %w", err)
	}
	if err := buildTieOutSheet(f, st, reg, cfg, periods, traces, cols); err != nil {
		return nil, fmt.Errorf("build workbook: tie-out: %w", err)
	}
	if cfg.Solve != nil {
		sp, err := buildSolveProjectionSheet(f, st, reg, cfg)
		if err != nil {
			return nil, fmt.Errorf("build workbook: solve projection: %w", err)
		}
		if err := buildSolveSheet(f, st, cfg, sp); err != nil {
			return nil, fmt.Errorf("build workbook: solve: %w", err)
		}
	}
	if cfg.Reserve != nil {
		guarCols, err := buildGuarProjectionSheet(f, st, reg, cfg)
		if err != nil {
			return nil, fmt.Errorf("build workbook: guar projection: %w", err)
		}
		if err := buildCommutationSheet(f, st, cfg, guarCols); err != nil {
			return nil, fmt.Errorf("build workbook: commutation: %w", err)
		}
		if cfg.Reserve.Vm20 != nil {
			if err := buildVm20ProjectionSheet(f, st, reg, cfg, cols); err != nil {
				return nil, fmt.Errorf("build workbook: vm20 projection: %w", err)
			}
		}
		// ul-model-reg-gmf (PR-3): the GMP-funded track + its commutation
		// stack, built before the Reserve demo (which reads the Gmp* names).
		// xxx-axxx (T-431): plus the alt-min chain's twin track/stack.
		if cfg.Reserve.ModelReg != nil {
			gmpCols, err := buildGmpProjectionSheet(f, st, reg, cfg)
			if err != nil {
				return nil, fmt.Errorf("build workbook: gmp projection: %w", err)
			}
			if err := buildGmpCommutationSheet(f, st, cfg, gmpCols); err != nil {
				return nil, fmt.Errorf("build workbook: gmp commutation: %w", err)
			}
			altGmpCols, err := buildAltMinGmpProjectionSheet(f, st, reg, cfg)
			if err != nil {
				return nil, fmt.Errorf("build workbook: alt-min gmp projection: %w", err)
			}
			if err := buildAltMinGmpCommutationSheet(f, st, cfg, altGmpCols); err != nil {
				return nil, fmt.Errorf("build workbook: alt-min gmp commutation: %w", err)
			}
		}
		if err := buildReserveDemoSheet(f, st, cfg, cols, guarCols); err != nil {
			return nil, fmt.Errorf("build workbook: reserve demo: %w", err)
		}
		if cfg.Reserve.Vm20 != nil {
			if err := buildNprCommutationSheet(f, st, cfg, guarCols); err != nil {
				return nil, fmt.Errorf("build workbook: npr commutation: %w", err)
			}
			if err := buildVm20Sheet(f, st, cfg, cols); err != nil {
				return nil, fmt.Errorf("build workbook: vm20: %w", err)
			}
		}
	}
	if err := buildReadmeSheet(f, st, cfg, prov); err != nil {
		return nil, fmt.Errorf("build workbook: readme: %w", err)
	}

	// T-025: trace-capture provenance stamp — last write before returning.
	if err := stampProvenance(f, prov); err != nil {
		return nil, fmt.Errorf("build workbook: provenance stamp: %w", err)
	}

	if idx, err := f.GetSheetIndex(SheetReadme); err == nil {
		f.SetActiveSheet(idx)
	}
	return f, nil
}

// stampProvenance writes the machine-readable custom document properties
// (DEC-6 / REQ-023). Reached only after a successful trace read, so
// RIPS.CaptureCalculationTrace is always true by construction.
func stampProvenance(f *excelize.File, prov Provenance) error {
	if err := f.SetDocProps(&excelize.DocProperties{
		Creator:     "RIPS audit-workbook builder",
		Description: "Offline live-formula reconstruction of one policy's monthly AV mechanics, tied out against engine output.",
	}); err != nil {
		return err
	}
	for _, p := range []excelize.CustomProperty{
		{Name: "RIPS.CaptureCalculationTrace", Value: true},
		{Name: "RIPS.RunID", Value: prov.RunID.String()},
		{Name: "RIPS.PolicyID", Value: prov.PolicyID},
		{Name: "RIPS.Commit", Value: prov.Commit},
	} {
		if err := f.SetCustomProps(p); err != nil {
			return err
		}
	}
	return nil
}
