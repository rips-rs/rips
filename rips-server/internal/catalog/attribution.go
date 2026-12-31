package catalog

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
)

// AttributionResult mirrors the Rust AttributionResult struct.
type AttributionResult struct {
	Strategy           string           `json:"strategy"`
	MortalityWaterfall []VariantResult  `json:"mortality_waterfall"`
	LapseWaterfall     []VariantResult  `json:"lapse_waterfall"`
	Stats              AttributionStats `json:"stats"`
}

// VariantResult holds one step in the waterfall.
type VariantResult struct {
	Label     VariantLabel        `json:"label"`
	CashFlows AggregatedCashFlows `json:"cash_flows"`
}

// VariantLabel describes which adjustments are active for this variant.
type VariantLabel struct {
	Axis            string `json:"axis"`
	Label           string `json:"label"`
	AdjustmentIndex int    `json:"adjustment_index"`
	AdjustmentName  string `json:"adjustment_name"`
}

// AggregatedCashFlows holds aggregated financial results.
type AggregatedCashFlows struct {
	TotalPvBenefits float64 `json:"total_pv_benefits"`
	TotalPvPremiums float64 `json:"total_pv_premiums"`
	TotalNpv        float64 `json:"total_npv"`
}

// AttributionStats holds processing statistics.
type AttributionStats struct {
	TotalVariants      int    `json:"total_variants"`
	PoliciesPerVariant int    `json:"policies_per_variant"`
	TotalProjections   int    `json:"total_projections"`
	ElapsedMs          uint64 `json:"elapsed_ms"`
}

// LoadAttributionResults reads the attribution JSON for a run.
func LoadAttributionResults(outputDir, runID string) (*AttributionResult, error) {
	if err := validateSafeRunID(runID); err != nil {
		return nil, err
	}
	path := filepath.Join(outputDir, "runs", runID+"_attribution.json")
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read attribution results: %w", err)
	}

	var result AttributionResult
	if err := json.Unmarshal(data, &result); err != nil {
		return nil, fmt.Errorf("parse attribution results: %w", err)
	}
	return &result, nil
}
