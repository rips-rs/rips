// Package engine handles spawning the rips-engine binary and parsing its
// JSON-lines progress output.
package engine

import (
	"encoding/json"
	"fmt"
)

// EventType discriminates the JSON-lines protocol variants.
type EventType string

const (
	EventRunStarted       EventType = "run_started"
	EventPhase            EventType = "phase"
	EventBlockProgress    EventType = "block_progress"
	EventPolicyError      EventType = "policy_error"
	EventValidationError  EventType = "validation_error"
	EventRunCompleted     EventType = "run_completed"
	EventRunFailed        EventType = "run_failed"
	EventBlockMonthResult EventType = "block_month_result"
	EventDirectionChange  EventType = "direction_change"
	EventWorkerReady      EventType = "worker_ready"
	EventJobDone          EventType = "job_done"
)

// ProgressEvent is the union of all JSON-lines events from rips-engine stdout.
// Only fields relevant to a given Type are populated.
type ProgressEvent struct {
	Type EventType `json:"type"`

	// run_started
	RunID         string `json:"run_id,omitempty"`
	JobID         string `json:"job_id,omitempty"`
	TotalPolicies int    `json:"total_policies,omitempty"`
	TotalBlocks   int    `json:"total_blocks,omitempty"`

	// worker_ready / job_done (internal to WarmPool)
	PID            int    `json:"pid,omitempty"`
	ExitCode       *int   `json:"exit_code,omitempty"`
	CacheHit       *bool  `json:"cache_hit,omitempty"`
	GitSHA         string `json:"git_sha,omitempty"`
	BuildTimestamp string `json:"build_timestamp,omitempty"`
	StderrFence    bool   `json:"stderr_fence,omitempty"`

	// phase
	Phase   string `json:"phase,omitempty"`
	Message string `json:"message,omitempty"`

	// block_progress
	BlocksCompleted   int   `json:"blocks_completed,omitempty"`
	BlocksTotal       int   `json:"blocks_total,omitempty"`
	PoliciesCompleted int   `json:"policies_completed,omitempty"`
	PoliciesTotal     int   `json:"policies_total,omitempty"`
	ElapsedMs         int64 `json:"elapsed_ms,omitempty"`

	// policy_error
	PolicyID string `json:"policy_id,omitempty"`
	BlockID  string `json:"block_id,omitempty"`

	// run_completed
	Status                    string                     `json:"status,omitempty"`
	ResultQuality             string                     `json:"result_quality,omitempty"`
	PublicationStatus         string                     `json:"publication_status,omitempty"`
	SuccessfulPolicies        int                        `json:"successful_policies,omitempty"`
	FailedPolicies            int                        `json:"failed_policies,omitempty"`
	BlocksProcessed           int                        `json:"blocks_processed,omitempty"`
	TotalTransactions         int64                      `json:"total_transactions,omitempty"`
	ManifestPath              string                     `json:"manifest_path,omitempty"`
	Timing                    *TimingBreakdown           `json:"timing,omitempty"`
	ReconciliationMode        string                     `json:"reconciliation_mode,omitempty"`
	FamilyReconciliationModes map[string]json.RawMessage `json:"family_reconciliation_modes,omitempty"`

	// run_failed / validation_error / policy_error
	Error string `json:"error,omitempty"`

	// block_month_result
	Month                 *uint32  `json:"month,omitempty"`
	CreditedRate          *float64 `json:"credited_rate,omitempty"`
	EarnedRate            *float64 `json:"earned_rate,omitempty"`
	TotalAccountValue     *float64 `json:"total_account_value,omitempty"`
	PolicyCount           *int     `json:"policy_count,omitempty"`
	PremiumsReceived      *float64 `json:"premiums_received,omitempty"`
	DeathClaimsPaid       *float64 `json:"death_claims_paid,omitempty"`
	SurrenderBenefitsPaid *float64 `json:"surrender_benefits_paid,omitempty"`
	MaturityBenefitsPaid  *float64 `json:"maturity_benefits_paid,omitempty"`
	ExpensesPaid          *float64 `json:"expenses_paid,omitempty"`
	PolicyChargesDeducted *float64 `json:"policy_charges_deducted,omitempty"`
	AcquisitionExpense    *float64 `json:"acquisition_expense,omitempty"`
	MaintenanceExpense    *float64 `json:"maintenance_expense,omitempty"`
	NetCashFlow           *float64 `json:"net_cash_flow,omitempty"`
	AssetMarketValue      *float64 `json:"asset_market_value,omitempty"`
	PolicyLoans           *float64 `json:"policy_loans,omitempty"`
	RealizedGains         *float64 `json:"realized_gains,omitempty"`

	// direction_change
	Kind             string   `json:"kind,omitempty"`
	PercentageChange *float64 `json:"percentage_change,omitempty"`
	Detail           string   `json:"detail,omitempty"`

	// common
	Timestamp string `json:"timestamp,omitempty"`
}

// TimingBreakdown contains per-phase timing from the engine.
//
// Non-overlapping, additive phases:
// DataLoadingMs + SetupMs + ProjectionMs + ReconcileMs + OutputMs + TeardownMs <= RunCompleted.ElapsedMs.
// Nested sub-spans (NOT additive):
//   - ReserveMs is a scaled share of ProjectionMs (ReserveMs <= ProjectionMs).
//   - LedgerWriteMs is a sub-span of OutputMs (LedgerWriteMs <= OutputMs).
type TimingBreakdown struct {
	DataLoadingMs uint64 `json:"data_loading_ms"`
	SetupMs       uint64 `json:"setup_ms"`
	ProjectionMs  uint64 `json:"projection_ms"`
	ReserveMs     uint64 `json:"reserve_ms"`
	ReconcileMs   uint64 `json:"reconcile_ms"`
	OutputMs      uint64 `json:"output_ms"`
	LedgerWriteMs uint64 `json:"ledger_write_ms"`
	TeardownMs    uint64 `json:"teardown_ms"`
}

// ParseEvent parses a single JSON line into a ProgressEvent.
func ParseEvent(line []byte) (*ProgressEvent, error) {
	var ev ProgressEvent
	if err := json.Unmarshal(line, &ev); err != nil {
		return nil, fmt.Errorf("parse progress event: %w", err)
	}
	if ev.Type == "" {
		return nil, fmt.Errorf("progress event missing 'type' field")
	}
	return &ev, nil
}
