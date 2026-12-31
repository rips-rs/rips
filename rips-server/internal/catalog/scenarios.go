package catalog

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
)

// ScenarioResults holds the output of a multi-scenario run.
type ScenarioResults struct {
	RunID            string            `json:"run_id"`
	NumScenarios     int               `json:"num_scenarios"`
	TotalElapsedMs   uint64            `json:"total_elapsed_ms"`
	ProjectionMonths uint32            `json:"projection_months"`
	Scenarios        []ScenarioSummary `json:"scenarios"`
}

// ScenarioSummary holds per-scenario aggregate results.
type ScenarioSummary struct {
	ScenarioIndex          uint32             `json:"scenario_index"`
	BlocksProcessed        int                `json:"blocks_processed"`
	ElapsedMs              uint64             `json:"elapsed_ms"`
	FinalTotalAccountValue float64            `json:"final_total_account_value"`
	FinalPolicyCount       int                `json:"final_policy_count"`
	TotalNetCashFlow       float64            `json:"total_net_cash_flow"`
	FinalReserves          map[string]float64 `json:"final_reserves"`
}

// LoadScenarioResults reads the scenario results JSON for a run.
func LoadScenarioResults(outputDir, runID string) (*ScenarioResults, error) {
	if err := validateSafeRunID(runID); err != nil {
		return nil, err
	}
	path := filepath.Join(outputDir, "runs", runID+"_scenarios.json")
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read scenario results: %w", err)
	}

	var result ScenarioResults
	if err := json.Unmarshal(data, &result); err != nil {
		return nil, fmt.Errorf("parse scenario results: %w", err)
	}
	return &result, nil
}
