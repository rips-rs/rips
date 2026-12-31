package catalog

import "sort"

const (
	// DefaultAuditPageSize is the default number of audited policies loaded per
	// page on /runs/{id}/audit to bound ClickHouse and HTML memory usage.
	DefaultAuditPageSize = 25
	// MaxAuditPageSize caps user-supplied ?page_size= values.
	MaxAuditPageSize = 100
)

// AuditPageOptions controls policy-detail pagination on /runs/{id}/audit.
type AuditPageOptions struct {
	Page     int
	PageSize int
	PolicyID string
}

func sliceAuditPolicyIDs(allPolicyIDs []string, opts AuditPageOptions) (sliced []string, page, pageSize, totalPages int) {
	pageSize = opts.PageSize
	if pageSize <= 0 {
		pageSize = DefaultAuditPageSize
	}
	if pageSize > MaxAuditPageSize {
		pageSize = MaxAuditPageSize
	}

	if opts.PolicyID != "" {
		for _, pid := range allPolicyIDs {
			if pid == opts.PolicyID {
				return []string{pid}, 1, pageSize, 1
			}
		}
		return []string{}, 1, pageSize, 1
	}

	totalPages = 1
	if len(allPolicyIDs) > 0 {
		totalPages = (len(allPolicyIDs) + pageSize - 1) / pageSize
	}
	page = opts.Page
	if page < 1 {
		page = 1
	}
	if page > totalPages {
		page = totalPages
	}
	if len(allPolicyIDs) == 0 {
		return []string{}, page, pageSize, totalPages
	}
	start := (page - 1) * pageSize
	end := start + pageSize
	if end > len(allPolicyIDs) {
		end = len(allPolicyIDs)
	}
	return allPolicyIDs[start:end], page, pageSize, totalPages
}

// AuditOutput is the top-level audit detail for a projection run,
// reconstructed from ClickHouse tracestore tables by BuildAuditFromClickhouse.
type AuditOutput struct {
	RunID            string              `json:"run_id"`
	AuditCount       int                 `json:"audit_count"`
	Page             int                 `json:"page,omitempty"`
	PageSize         int                 `json:"page_size,omitempty"`
	TotalPages       int                 `json:"total_pages,omitempty"`
	PolicyFilter     string              `json:"policy_filter,omitempty"`
	SelectionSummary string              `json:"selection_summary"`
	Policies         []AuditPolicyOutput `json:"policies"`
	// Blocks carries block-level asset + liability aggregate rollforwards
	// reconstructed from ClickHouse block_asset_monthly + policy_monthly_period.
	Blocks []BlockRollforward `json:"blocks,omitempty"`
	// CatalogStatus indicates whether the formula catalog was available when
	// the audit was reconstructed. BuildAuditFromClickhouse sets this to
	// CatalogStatusMissing when the catalog file for the run's engine_version
	// is absent.
	CatalogStatus CatalogStatus `json:"catalog_status"`
}

// BlockRollforward is one block's per-month asset + liability aggregates
// laid side-by-side for the audit page.
type BlockRollforward struct {
	BlockID string            `json:"block_id"`
	Periods []BlockMonthlyRow `json:"periods"`
}

// BlockMonthlyRow is one month's snapshot for a block, covering the
// nine asset-side aggregates and the seven block-liability aggregates
// emitted by `emit_block_trace`. Missing fields default to zero so
// runs that only captured one side still render cleanly.
type BlockMonthlyRow struct {
	Month uint32 `json:"month"`

	// Asset aggregates. Flow figures are monthly (what moved through
	// the portfolio this month); `EarnedRate` is the monthly yield
	// derived from them. Multiply flow columns × 12 to annualize.
	CouponIncomeBondsMonthly float64 `json:"coupon_income_bonds"`
	CouponIncomeMBSMonthly   float64 `json:"coupon_income_mbs"`
	SwapNetIncomeMonthly     float64 `json:"swap_net_income"`
	EarningBase              float64 `json:"earning_base"`
	EarnedRateMonthly        float64 `json:"earned_rate"`
	PortfolioCash            float64 `json:"portfolio_cash"`
	PortfolioBookValue       float64 `json:"portfolio_book_value"`
	PortfolioMarketValue     float64 `json:"portfolio_market_value"`
	MTMDelta                 float64 `json:"mtm_delta"`

	// Liability aggregates
	TotalPremium           float64 `json:"total_premium"`
	TotalDeathClaims       float64 `json:"total_death_claims"`
	TotalSurrenderBenefits float64 `json:"total_surrender_benefits"`
	TotalMaturityBenefits  float64 `json:"total_maturity_benefits"`
	TotalExpenses          float64 `json:"total_expenses"`
	NetCashFlow            float64 `json:"net_cash_flow"`
	TotalAccountValue      float64 `json:"total_account_value"`
	InforceCount           float64 `json:"inforce_count"`
}

// AuditPolicyOutput contains the current and guaranteed rollforwards for one policy.
type AuditPolicyOutput struct {
	PolicyID              string               `json:"policy_id"`
	CurrentRollforward    []AuditMonthlyPeriod `json:"current_rollforward"`
	GuaranteedRollforward *AuditProjection     `json:"guaranteed_rollforward,omitempty"`
}

// AuditProjection is the guaranteed-basis inner loop projection.
type AuditProjection struct {
	ProductID           string               `json:"product_id"`
	Periods             []AuditMonthlyPeriod `json:"periods"`
	PvPremiums          float64              `json:"pv_premiums"`
	PvDeathClaims       float64              `json:"pv_death_claims"`
	PvSurrenderBenefits float64              `json:"pv_surrender_benefits"`
	PvMaturityBenefits  float64              `json:"pv_maturity_benefits"`
	Npv                 float64              `json:"npv"`
	FinalAccountValue   float64              `json:"final_account_value"`
	TerminationReason   *string              `json:"termination_reason,omitempty"`
}

// AuditMonthlyPeriod is a single month from the audit rollforward.
// Contains all standard MonthlyPeriod fields plus optional CG detail.
type AuditMonthlyPeriod struct {
	Month             uint32          `json:"month"`
	BomAccountValue   float64         `json:"bom_account_value"`
	BomInforce        float64         `json:"bom_inforce"`
	Premium           float64         `json:"premium"`
	CoiCharge         float64         `json:"coi_charge"`
	ExpenseCharges    float64         `json:"expense_charges"`
	InterestCredited  float64         `json:"interest_credited"`
	DeathBenefit      float64         `json:"death_benefit"`
	DeathClaims       float64         `json:"death_claims"`
	SurrenderValue    float64         `json:"surrender_value"`
	SurrenderBenefits float64         `json:"surrender_benefits"`
	EomAccountValue   float64         `json:"eom_account_value"`
	EomInforce        float64         `json:"eom_inforce"`
	MortalityRate     float64         `json:"mortality_rate"`
	LapseRate         float64         `json:"lapse_rate"`
	NlgActive         bool            `json:"nlg_active"`
	LoanBalance       float64         `json:"loan_balance"`
	CgDetail          *CgBucketDetail `json:"cg_detail,omitempty"`

	// Reserves carries the per-valuation-basis reserve breakdown for
	// this month, reconstructed from `reserve.{basis}.*` calculation-
	// trace records emitted by the recipe-driven dispatcher when an
	// audit-flagged policy is computed under a non-identity recipe.
	// Empty for runs where no reserves were computed for this policy
	// or where the recipe took the legacy fast path (Phase 0 identity).
	Reserves map[string]AuditReserveBreakdown `json:"reserves,omitempty"`
}

// AuditReserveRow pairs a valuation basis name with its breakdown.
// Used by templates that want a deterministic row order — Go's `range`
// over a map iterates in random order, which destabilizes the audit
// page's row layout between renders.
type AuditReserveRow struct {
	BasisName string
	Breakdown AuditReserveBreakdown
}

// SortedReserves returns the period's reserve breakdowns as a slice
// ordered alphabetically by basis name. Empty slice when the period
// has no reserves (Reserves field is nil/empty).
func (p AuditMonthlyPeriod) SortedReserves() []AuditReserveRow {
	if len(p.Reserves) == 0 {
		return nil
	}
	out := make([]AuditReserveRow, 0, len(p.Reserves))
	for k, v := range p.Reserves {
		out = append(out, AuditReserveRow{BasisName: k, Breakdown: v})
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].BasisName < out[j].BasisName
	})
	return out
}

// HasReserves on AuditPolicyOutput returns true iff any of the
// policy's monthly periods captured a reserve breakdown. Lets the
// template skip the section header for policies that ran only legacy
// recipes.
func (p AuditPolicyOutput) HasReserves() bool {
	for _, mp := range p.CurrentRollforward {
		if len(mp.Reserves) > 0 {
			return true
		}
	}
	return false
}

// AuditReserveBreakdown is the top-level component view of a single
// reserve evaluation. Mirrors the numeric line items from
// `flexible::breakdown::ReserveBreakdown`. Per-floor / per-offset /
// per-segment / per-scenario detail stays in the trace itself —
// callers click through into `/runs/.../trace/{m}/field/reserve.{basis}.{component}`
// for the full audit drill-down.
type AuditReserveBreakdown struct {
	// NSL is the regulatory blank value: `floored + offset_total`.
	// When the recipe declares `MaxOf` reporting, the posted value is
	// `Reported`; otherwise downstream consumers fall back to NSL.
	Nsl           float64 `json:"nsl"`
	Subtotal      float64 `json:"subtotal"`
	Floored       float64 `json:"floored"`
	Crvm          float64 `json:"crvm"`
	Prospective   float64 `json:"prospective"`
	AdequacyRatio float64 `json:"adequacy_ratio"`
	Deficiency    float64 `json:"deficiency"`
	OffsetTotal   float64 `json:"offset_total"`
	// Reported is populated only when the recipe's
	// `reported_reserve_rule` is `MaxOf` (Phase 14). When `nil`,
	// downstream consumers report `NSL` as the posted value.
	Reported *float64 `json:"reported,omitempty"`
}

// CgBucketDetail captures the full CG waterfall for one period.
type CgBucketDetail struct {
	BomCg1           float64 `json:"bom_cg1"`
	BomCg2           float64 `json:"bom_cg2"`
	BomCg3           float64 `json:"bom_cg3"`
	BomCgTotal       float64 `json:"bom_cg_total"`
	GrossPremium     float64 `json:"gross_premium"`
	NetPremium       float64 `json:"net_premium"`
	PremiumRoutedTo  string  `json:"premium_routed_to"`
	AdminFee         float64 `json:"admin_fee"`
	ExpenseCharge    float64 `json:"expense_charge"`
	CoiTableUsed     string  `json:"coi_table_used"`
	CgCoiRate        float64 `json:"cg_coi_rate"`
	CgNaar           float64 `json:"cg_naar"`
	CgCoiCharge      float64 `json:"cg_coi_charge"`
	TotalCharges     float64 `json:"total_charges"`
	ChargesFromCg3   float64 `json:"charges_from_cg3"`
	ChargesFromCg2   float64 `json:"charges_from_cg2"`
	ChargesFromCg1   float64 `json:"charges_from_cg1"`
	Cg1Interest      float64 `json:"cg1_interest"`
	Cg2Interest      float64 `json:"cg2_interest"`
	Cg3Interest      float64 `json:"cg3_interest"`
	AnnualCharge     float64 `json:"annual_charge"`
	EomCg1           float64 `json:"eom_cg1"`
	EomCg2           float64 `json:"eom_cg2"`
	EomCg3           float64 `json:"eom_cg3"`
	EomCgTotal       float64 `json:"eom_cg_total"`
	NlgTestPerformed bool    `json:"nlg_test_performed"`
	NlgTestPassed    bool    `json:"nlg_test_passed"`
}
