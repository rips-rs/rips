package catalog

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
)

// MonthlyBlockResult is one month's aggregated results for a block.
type MonthlyBlockResult struct {
	Month                uint32             `json:"month"`
	CreditedRate         float64            `json:"credited_rate"`
	EarnedRate           float64            `json:"earned_rate"`
	CashFlows            CashFlows          `json:"cash_flows"`
	EndingAssetPortfolio *AssetPortfolio    `json:"ending_asset_portfolio,omitempty"`
	TotalAccountValue    float64            `json:"total_account_value"`
	TotalReserves        map[string]float64 `json:"total_reserves,omitempty"`
	TotalPolicyLoans     float64            `json:"total_policy_loans"`
	PolicyCount          int                `json:"policy_count"`
	RealizedGains        float64            `json:"realized_gains"`
}

// AssetPortfolio contains aggregate asset position data.
type AssetPortfolio struct {
	Cash        float64 `json:"cash"`
	BookValue   float64 `json:"book_value"`
	MarketValue float64 `json:"market_value"`
	PolicyLoans float64 `json:"policy_loans"`
}

// CashFlows contains aggregated cash flow components.
type CashFlows struct {
	PremiumsReceived      float64 `json:"premiums_received"`
	DeathClaimsPaid       float64 `json:"death_claims_paid"`
	SurrenderBenefitsPaid float64 `json:"surrender_benefits_paid"`
	MaturityBenefitsPaid  float64 `json:"maturity_benefits_paid"`
	ExpensesPaid          float64 `json:"expenses_paid"`
	PolicyChargesDeducted float64 `json:"policy_charges_deducted"`
	AcquisitionExpense    float64 `json:"acquisition_expense"`
	MaintenanceExpense    float64 `json:"maintenance_expense"`
	NetCashFlow           float64 `json:"net_cash_flow"`
}

// LoadMonthlyResults reads the monthly results JSON for a run.
// Returns block_id → []MonthlyBlockResult.
func LoadMonthlyResults(outputDir, runID string) (map[string][]MonthlyBlockResult, error) {
	if err := validateSafeRunID(runID); err != nil {
		return nil, err
	}
	path := filepath.Join(outputDir, "runs", runID+"_monthly.json")
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read monthly results: %w", err)
	}

	var results map[string][]MonthlyBlockResult
	if err := json.Unmarshal(data, &results); err != nil {
		return nil, fmt.Errorf("parse monthly results: %w", err)
	}
	return results, nil
}
