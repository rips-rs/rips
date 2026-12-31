package catalog

// trace_clickhouse.go — ClickHouse-backed Stage 3 trace viewer functions.
//
// This file provides ClickHouse read paths for the four trace handlers
// (runTraceIndex, runTracePolicy, runTraceMonth, runTraceField) and the
// runDetail existence check, complementing the existing JSONL-backed functions
// in trace.go.
//
// Satisfies: REQ-001 through REQ-004, REQ-015, REQ-016, REQ-036.

import (
	"context"
	"fmt"
	"log/slog"
	"sort"
	"strings"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
	"golang.org/x/sync/errgroup"
)

// HasTraceData reports whether any rows exist in policy_monthly_period for
// the given run. Uses SELECT 1 ... LIMIT 1 for a cheap MergeTree existence
// check — ClickHouse short-circuits on the first matching data part when
// run_id is the first primary key column.
//
// On any error (connection failure, timeout, absent table), HasTraceData
// returns (false, nil) — non-fatal per REQ-016. The error is logged at
// slog.Warn so operators can investigate without surfacing to users.
func HasTraceData(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID) (bool, error) {
	var sentinel int
	err := conn.QueryRow(ctx, `
		SELECT 1
		FROM policy_monthly_period
		WHERE run_id = $1
		LIMIT 1
	`, runID).Scan(&sentinel)
	if err != nil {
		// Absorb: "no rows" and connection errors both result in false.
		// Log so operators can investigate ClickHouse connectivity issues.
		slog.Warn("HasTraceData: query failed (non-fatal)", "run_id", runID, "error", err)
		return false, nil
	}
	return sentinel == 1, nil
}

// policyHasTraceData reports whether at least one row exists in
// policy_monthly_period for (runID, policyID) across any month.
func policyHasTraceData(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID, policyID string) (bool, error) {
	rows, err := conn.Query(ctx, `
		SELECT 1
		FROM policy_monthly_period
		WHERE run_id = $1 AND policy_id = $2
		LIMIT 1
	`, runID, policyID)
	if err != nil {
		return false, err
	}
	defer rows.Close()
	hasRow := rows.Next()
	if err := rows.Err(); err != nil {
		return false, err
	}
	return hasRow, nil
}

// ListTracedPoliciesFromClickhouse returns the distinct policy IDs in
// policy_monthly_period for the given run, ordered for deterministic rendering.
//
// policy_monthly_period is the authoritative witness table (not policy_calculation_trace)
// because it is always populated on tracestore runs regardless of audit_set or
// write_calculation_trace settings. See impl-tcutover-002 in rips-decisions.jsonl.
//
// Returns (nil, nil) — not an error — when no rows are found for the run (REQ-010).
// The handler interprets nil as "no CH data" and falls back to JSONL.
func ListTracedPoliciesFromClickhouse(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID) ([]string, error) {
	return listTracedPoliciesConn(ctx, conn, runID)
}

// LookupEngineVersion is a thin exported wrapper around the unexported
// lookupEngineVersion function in audit_clickhouse.go. It is used by handlers
// in the web package, which cannot call the unexported function directly.
//
// Returns ("", nil) when no rows exist for the run in policy_calculation_trace
// (the opt-in Slice 4 table). Callers should treat "" as catalog-absent.
func LookupEngineVersion(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID) (string, error) {
	return lookupEngineVersion(ctx, conn, runID)
}

// LoadPolicyTraceFromClickhouse assembles a TraceBundle from the three
// tracestore tables for a single policy. The caller (the handler) has already
// resolved engineVersion via LookupEngineVersion before calling this function.
//
// Three sequential queries are issued (one per table) rather than a JOIN;
// this matches the BuildAuditFromClickhouse precedent and is faster for
// per-policy shapes against MergeTree primary key predicates. See
// impl-tcutover-003 in rips-decisions.jsonl.
//
//   - Query 1: policy_monthly_period → one CalculationRecord per value column
//     per month (true CyclePhases), plus derived per-contract companions
//   - Query 2: policy_reserve_breakdown → reserve + CG detail records
//   - Query 3: policy_calculation_trace → formula-decorated records (opt-in)
//
// Returns (nil, nil) when query 1 returns no rows for the policy — the handler
// interprets nil as "no CH data for this policy" and falls back to JSONL (REQ-009).
//
// engineVersion may be "" when lookup returned nothing; in that case formula
// decoration is skipped and CatalogStatus = Missing on the returned bundle.
func LoadPolicyTraceFromClickhouse(
	ctx context.Context,
	conn clickhouse.Conn,
	runID uuid.UUID,
	policyID string,
	engineVersion string,
) (*TraceBundle, error) {
	return LoadPolicyTraceFromClickhouseInDir(ctx, conn, runID, policyID, engineVersion, "")
}

// LoadPolicyTraceFromClickhouseInDir is identical to LoadPolicyTraceFromClickhouse
// but resolves calculation_formulas under dataDir when non-empty.
func LoadPolicyTraceFromClickhouseInDir(
	ctx context.Context,
	conn clickhouse.Conn,
	runID uuid.UUID,
	policyID string,
	engineVersion string,
	dataDir string,
) (*TraceBundle, error) {
	return loadPolicyTraceFromClickhouseFiltered(ctx, conn, runID, policyID, engineVersion, dataDir, nil)
}

// LoadPolicyTraceMonthsFromClickhouseInDir loads trace data for a single policy
// filtered to a small set of months (e.g., [m] for the month view or [m-1, m]
// for the field drill-down view), executing all three ClickHouse queries
// concurrently via errgroup instead of fetching all 600 months serially.
func LoadPolicyTraceMonthsFromClickhouseInDir(
	ctx context.Context,
	conn clickhouse.Conn,
	runID uuid.UUID,
	policyID string,
	engineVersion string,
	dataDir string,
	months []uint32,
) (*TraceBundle, error) {
	return loadPolicyTraceFromClickhouseFiltered(ctx, conn, runID, policyID, engineVersion, dataDir, months)
}

func loadPolicyTraceFromClickhouseFiltered(
	ctx context.Context,
	conn clickhouse.Conn,
	runID uuid.UUID,
	policyID string,
	engineVersion string,
	dataDir string,
	months []uint32,
) (*TraceBundle, error) {
	// Load formula catalog (memoized in sync.Map) before fanning out queries.
	var formulaCat FormulaCatalog
	catalogStatus := CatalogStatusAvailable
	if engineVersion != "" {
		formulaCat, catalogStatus = LoadCatalogForVersionWithStatusInDir(dataDir, engineVersion)
	} else {
		catalogStatus = CatalogStatusMissing
	}

	var (
		periodRecs  []CalculationRecord
		reserveRows []reserveBreakdownRow
		traceRecs   []CalculationRecord
	)

	g, gctx := errgroup.WithContext(ctx)
	g.Go(func() error {
		var err error
		periodRecs, err = fetchPolicyMonthlyPeriodRecords(gctx, conn, runID, policyID, months)
		if err != nil {
			return fmt.Errorf("fetch policy_monthly_period for policy %s: %w", policyID, err)
		}
		return nil
	})
	g.Go(func() error {
		var err error
		reserveRows, err = fetchPolicyReserveRows(gctx, conn, runID, policyID, months)
		if err != nil {
			return fmt.Errorf("fetch policy_reserve_breakdown for policy %s: %w", policyID, err)
		}
		return nil
	})
	g.Go(func() error {
		var err error
		traceRecs, err = fetchPolicyTraceRecords(gctx, conn, runID, policyID, engineVersion, &formulaCat, catalogStatus, months)
		if err != nil {
			return fmt.Errorf("fetch policy_calculation_trace for policy %s: %w", policyID, err)
		}
		return nil
	})
	if err := g.Wait(); err != nil {
		return nil, err
	}

	if len(periodRecs) == 0 {
		// When filtered to specific month(s), distinguish "policy does not
		// exist in this run" (nil → 404) from "policy exists, just has no rows
		// for the requested month(s)" (non-nil empty TraceBundle → HTTP 200
		// empty month page, matching the pre-filter full-load behavior).
		if len(months) > 0 {
			exists, err := policyHasTraceData(ctx, conn, runID, policyID)
			if err != nil {
				return nil, fmt.Errorf("check policy_monthly_period existence for policy %s: %w", policyID, err)
			}
			if exists {
				return &TraceBundle{
					PolicyID:      policyID,
					ByKey:         make(map[TraceKey]int),
					ByBasisKey:    make(map[BasisTraceKey]int),
					CatalogStatus: catalogStatus,
				}, nil
			}
		}
		// No rows → no CH data for this policy → nil signals 404 / fallback.
		return nil, nil
	}
	reserveRecs := buildReserveCalculationRecords(reserveRows)

	// ── Assemble TraceBundle ──────────────────────────────────────────────────
	// Concatenate all records: monthly-period fields first, then reserve
	// components, then calculation trace (if any). Flat monthly-period records
	// that an exact calculation-trace record duplicates are dropped first so
	// the month view doesn't render both copies in the same phase group.
	periodRecs = dedupeFlatRecords(periodRecs, traceRecs)
	allRecords := make([]CalculationRecord, 0, len(periodRecs)+len(reserveRecs)+len(traceRecs))
	allRecords = append(allRecords, periodRecs...)
	allRecords = append(allRecords, reserveRecs...)
	allRecords = append(allRecords, traceRecs...)

	// Build ByKey and ByBasisKey indexes (preferring DefaultBasis in ByKey):
	// Current-basis wins in ByKey when both bases are present for (month, field).
	basisIndex := make(map[BasisTraceKey]int, len(allRecords))
	defaultIndex := make(map[TraceKey]int, len(allRecords))
	for i, r := range allRecords {
		basisIndex[BasisTraceKey{Basis: r.Basis, Month: r.Month, Field: r.Field}] = i
		key := TraceKey{Month: r.Month, Field: r.Field}
		if _, exists := defaultIndex[key]; !exists || r.Basis == DefaultBasis {
			defaultIndex[key] = i
		}
	}

	bundle := &TraceBundle{
		PolicyID:      policyID,
		Records:       allRecords,
		ByKey:         defaultIndex,
		ByBasisKey:    basisIndex,
		CatalogStatus: catalogStatus,
	}
	populateCalcInputValues(bundle)
	return bundle, nil
}

// monthFilterClause returns a SQL predicate suffix and additional bind args for
// filtering by an optional month list (empty = all months).
func monthFilterClause(months []uint32) (string, []any) {
	switch len(months) {
	case 0:
		return "", nil
	case 1:
		return " AND month = $3", []any{months[0]}
	case 2:
		return " AND month IN ($3, $4)", []any{months[0], months[1]}
	default:
		return " AND month IN ($3)", []any{months}
	}
}

// ── Internal fetch helpers ────────────────────────────────────────────────────

// tracePeriodRow is one policy_monthly_period row's value columns, in
// SELECT order. UInt8 flag columns scan as uint8 (0/1).
type tracePeriodRow struct {
	Month uint32

	BomAccountValue   float64
	BomInforce        float64
	Premium           float64
	CoiCharge         float64
	ExpenseCharges    float64
	InterestCredited  float64
	DeathBenefit      float64
	DeathClaims       float64
	SurrenderValue    float64
	SurrenderBenefits float64
	EomAccountValue   float64
	EomInforce        float64

	MortalityRate     float64
	LapseRate         float64
	AvReleasedAtDeath float64
	AvReleasedAtLapse float64
	PresentValue      float64

	NlgActive uint8

	LoanBalance  float64
	LoanAdvanced float64
	LoanRepaid   float64
	LoanInterest float64
	Overloan     uint8

	MaturityBenefit           float64
	WithdrawalAmount          float64
	WithdrawalSurrenderCharge float64
	WithdrawalFee             float64

	Tax7702Qualifies uint8
	Tax7702Limit     float64
	Tax7702Actual    float64
	Tax7702Excess    float64
	CvatDbIncrease   float64

	LapsePreventionTopUp float64
}

// fetchPolicyMonthlyPeriodRecords queries policy_monthly_period for a single
// policy and converts each row to CalculationRecords via
// monthlyPeriodRecords (one record per column, plus derived per-contract
// companions).
func fetchPolicyMonthlyPeriodRecords(
	ctx context.Context,
	conn chQueryConn,
	runID uuid.UUID,
	policyID string,
	months []uint32,
) ([]CalculationRecord, error) {
	// Every value column except premium_refund. premium_refund is deliberately
	// NOT selected: the CH column is pool-level (engine.rs stores
	// refund × inforce) while the JSONL trace record of the same name is
	// per-contract — selecting it would put two different values under the
	// same (month, field, basis) key whenever calculation trace is also on.
	monthClause, extraArgs := monthFilterClause(months)
	args := append([]any{runID, policyID}, extraArgs...)
	rows, err := conn.Query(ctx, `
		SELECT
			month,
			bom_account_value, bom_inforce,
			premium, coi_charge, expense_charges, interest_credited,
			death_benefit, death_claims, surrender_value, surrender_benefits,
			eom_account_value, eom_inforce,
			mortality_rate, lapse_rate,
			av_released_at_death, av_released_at_lapse, present_value,
			nlg_active,
			loan_balance, loan_advanced, loan_repaid, loan_interest, overloan,
			maturity_benefit, withdrawal_amount, withdrawal_surrender_charge, withdrawal_fee,
			tax_7702_qualifies, tax_7702_limit, tax_7702_actual, tax_7702_excess,
			cvat_db_increase,
			lapse_prevention_top_up
		FROM policy_monthly_period
		WHERE run_id = $1 AND policy_id = $2`+monthClause+`
		ORDER BY month
	`, args...)
	if err != nil {
		return nil, fmt.Errorf("query policy_monthly_period: %w", err)
	}
	defer rows.Close()

	var out []CalculationRecord
	for rows.Next() {
		var r tracePeriodRow
		if err := rows.Scan(
			&r.Month,
			&r.BomAccountValue, &r.BomInforce,
			&r.Premium, &r.CoiCharge, &r.ExpenseCharges, &r.InterestCredited,
			&r.DeathBenefit, &r.DeathClaims, &r.SurrenderValue, &r.SurrenderBenefits,
			&r.EomAccountValue, &r.EomInforce,
			&r.MortalityRate, &r.LapseRate,
			&r.AvReleasedAtDeath, &r.AvReleasedAtLapse, &r.PresentValue,
			&r.NlgActive,
			&r.LoanBalance, &r.LoanAdvanced, &r.LoanRepaid, &r.LoanInterest, &r.Overloan,
			&r.MaturityBenefit, &r.WithdrawalAmount, &r.WithdrawalSurrenderCharge, &r.WithdrawalFee,
			&r.Tax7702Qualifies, &r.Tax7702Limit, &r.Tax7702Actual, &r.Tax7702Excess,
			&r.CvatDbIncrease,
			&r.LapsePreventionTopUp,
		); err != nil {
			return nil, fmt.Errorf("scan policy_monthly_period row: %w", err)
		}
		out = append(out, monthlyPeriodRecords(policyID, r)...)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate policy_monthly_period rows: %w", err)
	}
	return out, nil
}

// monthlyPeriodRecords converts one policy_monthly_period row into
// CalculationRecords with Basis="Current" and each field's true CyclePhase —
// matching the JSONL emitter in actuarial-math/src/flexible/engine_trace.rs so
// CH-sourced and JSONL-sourced month views group identically. Field names
// follow the JSONL emission convention; the one rename is the lapse_rate DB
// column → "lapse_rate_effective" record field.
//
// Three per-contract companions are derived by dividing the pool value by
// bom_inforce. Premium, expense, and COI charges are applied before any
// decrement, so the division is the exact inverse of the engine's own
// per_contract × inforce multiplication (within float rounding); this is what
// keeps the fund strip and contract-basis landing view alive on CH-sourced
// runs that did not opt into write_calculation_trace. When calculation trace
// IS on, the exact records shadow these (see dedupeFlatRecords).
func monthlyPeriodRecords(policyID string, r tracePeriodRow) []CalculationRecord {
	out := make([]CalculationRecord, 0, 36)
	emit := func(field, phase string, value float64) {
		out = append(out, CalculationRecord{
			PolicyID: policyID,
			Month:    r.Month,
			Field:    field,
			Value:    value,
			Basis:    DefaultBasis,
			Phase:    phase,
		})
	}

	emit("bom_account_value", "State", r.BomAccountValue)
	emit("bom_inforce", "State", r.BomInforce)
	emit("mortality_rate", "Assumption", r.MortalityRate)
	emit("lapse_prevention_top_up", "Assumption", r.LapsePreventionTopUp)
	emit("cvat_db_increase", "EnforceTaxLimits", r.CvatDbIncrease)
	emit("premium", "ApplyPremium", r.Premium)
	emit("nlg_active", "EvaluateNlg", float64(r.NlgActive))
	emit("expense_charges", "DeductExpenses", r.ExpenseCharges)
	emit("death_benefit", "CalcDeathBenefit", r.DeathBenefit)
	emit("coi_charge", "DeductCoi", r.CoiCharge)
	emit("interest_credited", "CreditInterest", r.InterestCredited)
	emit("death_claims", "ApplyMortality", r.DeathClaims)
	emit("av_released_at_death", "ApplyMortality", r.AvReleasedAtDeath)
	emit("loan_balance", "MaintainLoan", r.LoanBalance)
	emit("loan_advanced", "MaintainLoan", r.LoanAdvanced)
	emit("loan_repaid", "MaintainLoan", r.LoanRepaid)
	emit("loan_interest", "MaintainLoan", r.LoanInterest)
	emit("overloan", "MaintainLoan", float64(r.Overloan))
	emit("withdrawal_amount", "ProcessWithdrawal", r.WithdrawalAmount)
	emit("withdrawal_surrender_charge", "ProcessWithdrawal", r.WithdrawalSurrenderCharge)
	emit("withdrawal_fee", "ProcessWithdrawal", r.WithdrawalFee)
	emit("surrender_value", "CalcSurrenderValue", r.SurrenderValue)
	emit("tax_7702_qualifies", "Evaluate7702", float64(r.Tax7702Qualifies))
	emit("tax_7702_limit", "Evaluate7702", r.Tax7702Limit)
	emit("tax_7702_actual", "Evaluate7702", r.Tax7702Actual)
	emit("tax_7702_excess", "Evaluate7702", r.Tax7702Excess)
	// lapse_rate DB column → lapse_rate_effective field name (engine convention)
	emit("lapse_rate_effective", "ApplyLapse", r.LapseRate)
	emit("surrender_benefits", "ApplyLapse", r.SurrenderBenefits)
	emit("av_released_at_lapse", "ApplyLapse", r.AvReleasedAtLapse)
	emit("eom_account_value", "RecordEom", r.EomAccountValue)
	emit("eom_inforce", "RecordEom", r.EomInforce)
	emit("present_value", "RecordEom", r.PresentValue)
	emit("maturity_benefit", "RecordEom", r.MaturityBenefit)

	// Derived per-contract companions (pool / BOM inforce; exact inverse of
	// the engine's pre-decrement multiplication). Phases match the JSONL
	// emitters for the same field names.
	if r.BomInforce > 0 {
		emit("premium_per_contract", "Assumption", r.Premium/r.BomInforce)
		emit("expense_charge_per_contract", "Assumption", r.ExpenseCharges/r.BomInforce)
		emit("coi_charge_per_contract", "DeductCoi", r.CoiCharge/r.BomInforce)
	}

	return out
}

// dedupeFlatRecords drops flat monthly-period records that an exact
// calculation-trace record shadows on (Month, Field, Basis). Without this,
// runs with write_calculation_trace on would render the flat and exact copies
// as adjacent duplicate rows inside the same month-view phase group. Index
// resolution (ByKey/ByBasisKey) already prefers the later, exact record; this
// keeps the Records slice — and therefore the month view — clean too.
func dedupeFlatRecords(flat, exact []CalculationRecord) []CalculationRecord {
	if len(exact) == 0 {
		return flat
	}
	shadowed := make(map[BasisTraceKey]struct{}, len(exact))
	for _, r := range exact {
		shadowed[BasisTraceKey{Basis: r.Basis, Month: r.Month, Field: r.Field}] = struct{}{}
	}
	kept := make([]CalculationRecord, 0, len(flat))
	for _, r := range flat {
		if _, ok := shadowed[BasisTraceKey{Basis: r.Basis, Month: r.Month, Field: r.Field}]; !ok {
			kept = append(kept, r)
		}
	}
	return kept
}

// fetchPolicyReserveRows queries policy_reserve_breakdown for a single policy.
func fetchPolicyReserveRows(
	ctx context.Context,
	conn clickhouse.Conn,
	runID uuid.UUID,
	policyID string,
	months []uint32,
) ([]reserveBreakdownRow, error) {
	monthClause, extraArgs := monthFilterClause(months)
	args := append([]any{runID, policyID}, extraArgs...)
	rows, err := conn.Query(ctx, `
		SELECT month, basis_name, component, value
		FROM policy_reserve_breakdown
		WHERE run_id = $1 AND policy_id = $2`+monthClause+`
		ORDER BY month, basis_name, component
	`, args...)
	if err != nil {
		return nil, fmt.Errorf("query policy_reserve_breakdown: %w", err)
	}
	defer rows.Close()

	var out []reserveBreakdownRow
	for rows.Next() {
		var r reserveBreakdownRow
		r.policyID = policyID
		if err := rows.Scan(&r.month, &r.basisName, &r.component, &r.value); err != nil {
			return nil, fmt.Errorf("scan policy_reserve_breakdown row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate policy_reserve_breakdown rows: %w", err)
	}
	return out, nil
}

// buildReserveCalculationRecords converts reserve breakdown rows into
// CalculationRecord entries using the reserve.{basis_name}.{component}
// field name convention (parseable by parseReserveField).
//
// Rows with basis_name = "cg_detail" are skipped — they describe the CG
// waterfall as separate components and are not surfaced as individual
// CalculationRecord entries in the trace viewer.
func buildReserveCalculationRecords(rows []reserveBreakdownRow) []CalculationRecord {
	out := make([]CalculationRecord, 0, len(rows))
	for _, r := range rows {
		if r.basisName == "cg_detail" {
			continue
		}
		out = append(out, CalculationRecord{
			PolicyID: r.policyID,
			Month:    r.month,
			Field:    fmt.Sprintf("reserve.%s.%s", r.basisName, r.component),
			Value:    r.value,
			Basis:    DefaultBasis,
			Phase:    "ReserveCompute",
		})
	}
	return out
}

func isMissingTraceTableErr(err error) bool {
	if err == nil {
		return false
	}
	msg := err.Error()
	return strings.Contains(msg, "UNKNOWN_TABLE") ||
		strings.Contains(msg, "Code: 60") ||
		(strings.Contains(msg, "policy_calculation_trace") && strings.Contains(msg, "doesn't exist"))
}

// fetchPolicyTraceRecords queries policy_calculation_trace for a single policy
// and decorates each row with formula information from the catalog when available.
//
// When the catalog is missing or engineVersion is empty, formula fields are left
// nil (query-3-row-only records) or set to the sentinel string.
//
// Returns (nil, nil) only when the opt-in policy_calculation_trace table does
// not exist (UNKNOWN_TABLE / Code: 60); real ClickHouse query/connectivity
// errors are propagated.
func fetchPolicyTraceRecords(
	ctx context.Context,
	conn chQueryConn,
	runID uuid.UUID,
	policyID string,
	engineVersion string,
	cat *FormulaCatalog,
	catalogStatus CatalogStatus,
	months []uint32,
) ([]CalculationRecord, error) {
	monthClause, extraArgs := monthFilterClause(months)
	args := append([]any{runID, policyID}, extraArgs...)
	rows, err := conn.Query(ctx, `
		SELECT month, field, basis, phase, value
		FROM policy_calculation_trace
		WHERE run_id = $1 AND policy_id = $2`+monthClause+`
		ORDER BY month, basis, phase, field
	`, args...)
	if err != nil {
		if isMissingTraceTableErr(err) {
			slog.Warn("fetchPolicyTraceRecords: policy_calculation_trace table absent",
				"run_id", runID, "policy_id", policyID, "error", err)
			return nil, nil
		}
		return nil, fmt.Errorf("query policy_calculation_trace: %w", err)
	}
	defer rows.Close()

	var out []CalculationRecord
	for rows.Next() {
		var month uint32
		var field, basis, phase string
		var value float64
		if err := rows.Scan(&month, &field, &basis, &phase, &value); err != nil {
			return nil, fmt.Errorf("scan policy_calculation_trace row: %w", err)
		}

		rec := CalculationRecord{
			PolicyID: policyID,
			Month:    month,
			Field:    field,
			Value:    value,
			Basis:    basis,
			Phase:    phase,
		}

		// Decorate with formula and structural inputs from the catalog.
		if catalogStatus == CatalogStatusAvailable && cat != nil {
			if entry := cat.Find(field, basis, phase); entry != nil {
				formula := entry.FormulaTemplate
				rec.Formula = &formula
				rec.Inputs = buildInputRefs(entry, policyID, month, nil)
			}
		} else if catalogStatus == CatalogStatusMissing && engineVersion != "" {
			// AUDIT-5 sentinel: values are correct, formula reconstruction is not.
			sentinel := sentinelFormula(engineVersion)
			rec.Formula = &sentinel
		}

		out = append(out, rec)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate policy_calculation_trace rows: %w", err)
	}
	return out, nil
}

// buildInputRefs converts a FormulaCatalogEntry's structural inputs into
// InputRef values with lowercase source kind descriptors matching trace.go
// ("calc", "assumption", "inforce", "state", "literal", "scenario"),
// populating PolicyID/Month and resolving Value for "calc" and "literal" inputs.
func buildInputRefs(
	entry *FormulaCatalogEntry,
	policyID string,
	month uint32,
	resolveCalc func(month uint32, field string) (float64, bool),
) []InputRef {
	if len(entry.StructuralInputs) == 0 {
		return nil
	}
	refs := make([]InputRef, 0, len(entry.StructuralInputs))
	for _, si := range entry.StructuralInputs {
		ref := InputRef{
			Name: si.Name,
		}
		fieldOrValueField := func() string {
			if si.SourceValueField != nil {
				return *si.SourceValueField
			}
			if si.SourceField != nil {
				return *si.SourceField
			}
			return ""
		}
		switch si.SourceKind {
		case "calc":
			field := ""
			if si.SourceField != nil {
				field = *si.SourceField
			}
			ref.Source = InputSource{
				Kind:     "calc",
				PolicyID: policyID,
				Month:    month,
				Field:    field,
			}
			if resolveCalc != nil && field != "" {
				if val, ok := resolveCalc(month, field); ok {
					ref.Value = val
				}
			}
		case "assumption":
			group := ""
			if si.SourceGroup != nil {
				group = *si.SourceGroup
			}
			key := ""
			if si.SourceKeyTemplate != nil {
				key = *si.SourceKeyTemplate
			}
			ref.Source = InputSource{
				Kind:  "assumption",
				Group: group,
				Key:   key,
			}
		case "inforce":
			ref.Source = InputSource{
				Kind:  "inforce",
				Field: fieldOrValueField(),
			}
		case "state":
			ref.Source = InputSource{
				Kind:  "state",
				Field: fieldOrValueField(),
			}
		case "literal":
			val := 0.0
			if si.SourceValue != nil {
				val = *si.SourceValue
			}
			ref.Value = val
			ref.Source = InputSource{Kind: "literal"}
		case "scenario":
			scenarioID := ""
			if si.ScenarioID != nil {
				scenarioID = *si.ScenarioID
			}
			ref.Source = InputSource{
				Kind:       "scenario",
				ScenarioID: scenarioID,
				Field:      fieldOrValueField(),
			}
		default:
			ref.Source = InputSource{Kind: si.SourceKind}
		}
		refs = append(refs, ref)
	}
	return refs
}

// populateCalcInputValues resolves Value on "calc" InputRefs against the
// assembled TraceBundle (matching the record's own basis first, then falling
// back to the default basis for flat policy_monthly_period fields).
func populateCalcInputValues(bundle *TraceBundle) {
	if bundle == nil {
		return
	}
	for i := range bundle.Records {
		rec := &bundle.Records[i]
		for j := range rec.Inputs {
			in := &rec.Inputs[j]
			if in.Source.Kind != "calc" || in.Source.Field == "" {
				continue
			}
			if target := bundle.ResolveOnBasis(in.Source.Month, in.Source.Field, rec.Basis); target != nil {
				in.Value = target.Value
			} else if target := bundle.Resolve(in.Source.Month, in.Source.Field); target != nil {
				in.Value = target.Value
			}
		}
	}
}

// sortRecordsByKey sorts CalculationRecord slices by (Month, Basis, Phase, Field)
// for deterministic comparison in integration tests.
func sortRecordsByKey(records []CalculationRecord) {
	sort.Slice(records, func(i, j int) bool {
		a, b := &records[i], &records[j]
		if a.Month != b.Month {
			return a.Month < b.Month
		}
		if a.Basis != b.Basis {
			return a.Basis < b.Basis
		}
		if a.Phase != b.Phase {
			return a.Phase < b.Phase
		}
		return a.Field < b.Field
	})
}
