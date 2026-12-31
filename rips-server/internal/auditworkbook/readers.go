package auditworkbook

// readers.go — T-011/T-012: ClickHouse readers for the tie-out target values.
//
// Both readers take a clickhouse.Conn (same native connection the catalog
// readers use — obtain it via ledger.CHClient.Conn()) and read the two
// tracestore tables the alignment map points at (alignment.go).

import (
	"context"
	"errors"
	"fmt"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
)

// ErrNotFound is wrapped by readers when an optional ClickHouse dataset
// (reserve breakdown basis, solved_endowment_premium) has zero rows for the
// requested run/policy, allowing callers to distinguish absent optional sheets
// from real ClickHouse connectivity or query failures.
var ErrNotFound = errors.New("not found")

// PeriodRow is one policy-month of engine output from policy_monthly_period —
// the columns the tie-out alignment consumes, plus the inforce columns needed
// to recover per-contract values (ContractBasis in alignment.go).
type PeriodRow struct {
	Month            uint32
	BomAccountValue  float64
	BomInforce       float64
	Premium          float64
	CoiCharge        float64
	ExpenseCharges   float64
	InterestCredited float64
	DeathBenefit     float64
	EomAccountValue  float64
	EomInforce       float64
	SurrenderValue   float64
	MaturityBenefit  float64 // pool amount (AV × inforce − loan) on the maturity cycle; 0 elsewhere
}

// ReadMonthlyPeriods returns the golden policy's per-month engine values,
// ordered by month. A run with no rows returns a named error — the caller
// cannot tie out against nothing.
func ReadMonthlyPeriods(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID, policyID string) ([]PeriodRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT month, bom_account_value, bom_inforce, premium, coi_charge,
		       expense_charges, interest_credited, death_benefit,
		       eom_account_value, eom_inforce, surrender_value, maturity_benefit
		FROM policy_monthly_period
		WHERE run_id = $1 AND policy_id = $2
		ORDER BY month
	`, runID, policyID)
	if err != nil {
		return nil, fmt.Errorf("read policy_monthly_period: %w", err)
	}
	defer rows.Close()

	var out []PeriodRow
	for rows.Next() {
		var r PeriodRow
		if err := rows.Scan(&r.Month, &r.BomAccountValue, &r.BomInforce, &r.Premium,
			&r.CoiCharge, &r.ExpenseCharges, &r.InterestCredited, &r.DeathBenefit,
			&r.EomAccountValue, &r.EomInforce, &r.SurrenderValue, &r.MaturityBenefit); err != nil {
			return nil, fmt.Errorf("read policy_monthly_period: scan: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("read policy_monthly_period: %w", err)
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("policy_monthly_period has no rows for run %s policy %s: the run must set tracestore.write_monthly_periods and include the policy in the audit set (AuditConfig.sample_rate or policy_ids)", runID, policyID)
	}
	return out, nil
}

// ReadTraceEngineVersion returns the engine build (git commit key) recorded
// on the run's trace rows — the workbook's RIPS.Commit provenance value.
func ReadTraceEngineVersion(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID) (string, error) {
	var v string
	err := conn.QueryRow(ctx, `
		SELECT engine_version
		FROM policy_calculation_trace
		WHERE run_id = $1
		LIMIT 1
	`, runID).Scan(&v)
	if err != nil {
		return "", fmt.Errorf("read engine_version: %w", err)
	}
	if v == "" {
		return "", fmt.Errorf("policy_calculation_trace has no engine_version for run %s", runID)
	}
	return v, nil
}

// ReadTraceNAR returns per-month net amount at risk from
// policy_calculation_trace (field='net_amount_at_risk', basis='Current',
// phase='CalcNaar' — the per-contract intermediate the flat table does not
// carry). Absent trace data is a named error: the workbook's provenance stamp
// (T-025) must never be written without it.
func ReadTraceNAR(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID, policyID string) (map[uint32]float64, error) {
	rows, err := conn.Query(ctx, `
		SELECT month, value
		FROM policy_calculation_trace
		WHERE run_id = $1 AND policy_id = $2
		  AND field = 'net_amount_at_risk' AND basis = 'Current' AND phase = 'CalcNaar'
		ORDER BY month
	`, runID, policyID)
	if err != nil {
		return nil, fmt.Errorf("read policy_calculation_trace: %w", err)
	}
	defer rows.Close()

	nar := make(map[uint32]float64)
	for rows.Next() {
		var month uint32
		var value float64
		if err := rows.Scan(&month, &value); err != nil {
			return nil, fmt.Errorf("read policy_calculation_trace: scan: %w", err)
		}
		nar[month] = value
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("read policy_calculation_trace: %w", err)
	}
	if len(nar) == 0 {
		return nil, fmt.Errorf("policy_calculation_trace has no net_amount_at_risk rows for run %s policy %s: the run must set AuditConfig.capture_calculation_trace (and tracestore.write_calculation_trace)", runID, policyID)
	}
	return nar, nil
}

// TraceFields carries the per-contract trace intermediates the tie-out
// consumes, keyed by trace field name then month. Every SourceTrace column
// in the alignment table must have a full 1..N entry.
type TraceFields map[string]map[uint32]float64

// traceFieldSpecs enumerates the trace fields the workbook reads, with the
// exact (field, basis, phase) key each was verified to be emitted under.
var traceFieldSpecs = []struct {
	Field, Basis, Phase string
}{
	// engine_trace.rs::trace_record_naar — the per-contract NAR.
	{"net_amount_at_risk", "Current", "CalcNaar"},
	// engine_trace.rs::trace_calculate_surrender_value — the per-contract
	// surrender charge (leaf at phase Assumption). workbook-solve-for T-120.
	{"surrender_charge", "Current", "Assumption"},
}

// ReadTraceFields returns every trace field the tie-out consumes
// (traceFieldSpecs), each as a month→value map. Any field with zero rows is
// a named error — the workbook's provenance stamp must never be written
// against incomplete trace data.
func ReadTraceFields(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID, policyID string) (TraceFields, error) {
	out := make(TraceFields, len(traceFieldSpecs))
	for _, spec := range traceFieldSpecs {
		rows, err := conn.Query(ctx, `
			SELECT month, value
			FROM policy_calculation_trace
			WHERE run_id = $1 AND policy_id = $2
			  AND field = $3 AND basis = $4 AND phase = $5
			ORDER BY month
		`, runID, policyID, spec.Field, spec.Basis, spec.Phase)
		if err != nil {
			return nil, fmt.Errorf("read policy_calculation_trace (%s): %w", spec.Field, err)
		}
		vals := make(map[uint32]float64)
		for rows.Next() {
			var month uint32
			var value float64
			if err := rows.Scan(&month, &value); err != nil {
				rows.Close()
				return nil, fmt.Errorf("read policy_calculation_trace (%s): scan: %w", spec.Field, err)
			}
			vals[month] = value
		}
		if err := rows.Err(); err != nil {
			rows.Close()
			return nil, fmt.Errorf("read policy_calculation_trace (%s): %w", spec.Field, err)
		}
		rows.Close()
		if len(vals) == 0 {
			return nil, fmt.Errorf("policy_calculation_trace has no %s rows for run %s policy %s: the run must set AuditConfig.capture_calculation_trace (and tracestore.write_calculation_trace)", spec.Field, runID, policyID)
		}
		out[spec.Field] = vals
	}
	return out, nil
}

// ReadReserveComponents returns the policy_reserve_breakdown component→value
// map for one (policy, basis, month) — the reserve demonstration's tie-out
// targets (workbook-reserve-validation). Zero rows is a named error: a
// reserve workbook must never build against an absent basis.
func ReadReserveComponents(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID, policyID, basisName string, month uint32) (map[string]float64, error) {
	rows, err := conn.Query(ctx, `
		SELECT component, value
		FROM policy_reserve_breakdown
		WHERE run_id = $1 AND policy_id = $2 AND basis_name = $3 AND month = $4
	`, runID, policyID, basisName, month)
	if err != nil {
		return nil, fmt.Errorf("read policy_reserve_breakdown: %w", err)
	}
	defer rows.Close()
	out := make(map[string]float64)
	for rows.Next() {
		var component string
		var value float64
		if err := rows.Scan(&component, &value); err != nil {
			return nil, fmt.Errorf("read policy_reserve_breakdown: scan: %w", err)
		}
		out[component] = value
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("read policy_reserve_breakdown: %w", err)
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("policy_reserve_breakdown has no rows for run %s policy %s basis %q month %d (%w): the run must configure inner_loop bases with tracestore.write_reserve_breakdowns", runID, policyID, basisName, month, ErrNotFound)
	}
	return out, nil
}

// ReadSolvedEndowmentPremium returns the setup-time solved endowment premium
// the engine emitted for the policy (workbook-solve-for REQ-121: one
// solved_endowment_premium trace record at month 1). A run that used the
// SolveToMaturity strategy but emitted no record is a named error; callers
// deciding whether a run IS a solve run should consult the run config, not
// this reader.
func ReadSolvedEndowmentPremium(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID, policyID string) (float64, error) {
	rows, err := conn.Query(ctx, `
		SELECT value
		FROM policy_calculation_trace
		WHERE run_id = $1 AND policy_id = $2
		  AND field = 'solved_endowment_premium' AND basis = 'Current' AND phase = 'Assumption'
		  AND month = 1
	`, runID, policyID)
	if err != nil {
		return 0, fmt.Errorf("read solved_endowment_premium: %w", err)
	}
	defer rows.Close()
	var vals []float64
	for rows.Next() {
		var v float64
		if err := rows.Scan(&v); err != nil {
			return 0, fmt.Errorf("read solved_endowment_premium: scan: %w", err)
		}
		vals = append(vals, v)
	}
	if err := rows.Err(); err != nil {
		return 0, fmt.Errorf("read solved_endowment_premium: %w", err)
	}
	switch len(vals) {
	case 0:
		return 0, fmt.Errorf("policy_calculation_trace has no solved_endowment_premium row for run %s policy %s (%w): the run must use premium_strategy solve_to_maturity with trace capture on (see data/projection-assumptions/solve_endowment.toml)", runID, policyID, ErrNotFound)
	case 1:
		return vals[0], nil
	default:
		return 0, fmt.Errorf("policy_calculation_trace has %d solved_endowment_premium rows for run %s policy %s, want exactly 1", len(vals), runID, policyID)
	}
}
