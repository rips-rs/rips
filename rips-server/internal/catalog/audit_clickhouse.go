package catalog

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"log/slog"
	"sort"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"
	"golang.org/x/sync/errgroup"
)

type chQueryConn interface {
	Query(ctx context.Context, query string, args ...any) (driver.Rows, error)
	QueryRow(ctx context.Context, query string, args ...any) driver.Row
}

// BuildAuditFromClickhouse produces a paginated AuditOutput (default page 1 of
// DefaultAuditPageSize policies + full block-level rollforwards) from the four
// tracestore ClickHouse tables.
func BuildAuditFromClickhouse(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID) (*AuditOutput, error) {
	return BuildAuditFromClickhouseWithOptions(ctx, conn, runID, "", AuditPageOptions{
		Page:     1,
		PageSize: DefaultAuditPageSize,
	})
}

// BuildAuditFromClickhouseWithOptions produces an AuditOutput scoped to the
// paginated policy slice requested in opts (matching policy_monthly_period's
// ORDER BY (run_id, policy_id, month) prefix) plus block-level rollforwards.
func BuildAuditFromClickhouseWithOptions(
	ctx context.Context,
	conn clickhouse.Conn,
	runID uuid.UUID,
	dataDir string,
	opts AuditPageOptions,
) (*AuditOutput, error) {
	return buildAuditFromClickhouseConn(ctx, conn, runID, dataDir, opts)
}

func buildAuditFromClickhouseConn(
	ctx context.Context,
	conn chQueryConn,
	runID uuid.UUID,
	dataDir string,
	opts AuditPageOptions,
) (*AuditOutput, error) {
	// --- 1, 2, 4, 5: Run independent ClickHouse metadata/block queries concurrently ---
	var (
		allPolicyIDs  []string
		assetRows     []blockAssetRow
		liabilityRows []blockLiabilityRow
		engineVersion string
	)

	g1, gctx1 := errgroup.WithContext(ctx)
	g1.Go(func() error {
		var err error
		allPolicyIDs, err = listTracedPoliciesConn(gctx1, conn, runID)
		if err != nil {
			return fmt.Errorf("list traced policies: %w", err)
		}
		return nil
	})
	g1.Go(func() error {
		var err error
		assetRows, err = fetchBlockAssets(gctx1, conn, runID)
		if err != nil {
			return fmt.Errorf("fetch block assets: %w", err)
		}
		return nil
	})
	g1.Go(func() error {
		rows, err := fetchBlockLiability(gctx1, conn, runID)
		if err != nil {
			return fmt.Errorf("fetch block liability: %w", err)
		}
		liabilityRows = rows
		return nil
	})
	g1.Go(func() error {
		ver, err := lookupEngineVersion(gctx1, conn, runID)
		if err != nil {
			slog.Warn("lookupEngineVersion failed; proceeding without formula catalog",
				"run_id", runID, "error", err)
			return nil
		}
		engineVersion = ver
		return nil
	})
	if err := g1.Wait(); err != nil {
		return nil, err
	}

	if len(allPolicyIDs) == 0 && len(assetRows) == 0 {
		// No tracestore data written for this run.
		return nil, nil
	}

	pagePolicyIDs, page, pageSize, totalPages := sliceAuditPolicyIDs(allPolicyIDs, opts)

	// --- 3. Fetch bounded policy_monthly_period & policy_reserve_breakdown concurrently ---
	var periodRows []monthlyPeriodRow
	var reserveRows []reserveBreakdownRow
	if len(pagePolicyIDs) > 0 {
		g2, gctx2 := errgroup.WithContext(ctx)
		g2.Go(func() error {
			var err error
			periodRows, err = fetchMonthlyPeriodsForPolicies(gctx2, conn, runID, pagePolicyIDs)
			if err != nil {
				return fmt.Errorf("fetch monthly periods: %w", err)
			}
			return nil
		})
		g2.Go(func() error {
			var err error
			reserveRows, err = fetchReserveBreakdownsForPolicies(gctx2, conn, runID, pagePolicyIDs)
			if err != nil {
				return fmt.Errorf("fetch reserve breakdowns: %w", err)
			}
			return nil
		})
		if err := g2.Wait(); err != nil {
			return nil, err
		}
	}

	// --- 6. Check formula catalog availability ---
	catalogStatus := CatalogStatusAvailable
	if engineVersion != "" {
		_, catalogStatus = LoadCatalogForVersionWithStatusInDir(dataDir, engineVersion)
	} else {
		catalogStatus = CatalogStatusMissing
	}

	// --- 7. Assemble per-policy AuditPolicyOutput for the requested page ---
	byPolicy := groupMonthlyPeriods(periodRows)
	reserveByKey := groupReservesByPolicyMonth(reserveRows)

	policies := make([]AuditPolicyOutput, 0, len(pagePolicyIDs))
	for _, pid := range pagePolicyIDs {
		periods := byPolicy[pid]
		if len(periods) == 0 {
			continue
		}
		auditPeriods := make([]AuditMonthlyPeriod, 0, len(periods))
		for _, p := range periods {
			ap := toAuditMonthlyPeriod(p)

			key := policyMonthKey{policyID: pid, month: p.month}
			if basisRows, ok := reserveByKey[key]; ok {
				ap.Reserves = buildReserveBreakdowns(basisRows)
				ap.CgDetail = buildCgDetail(basisRows)
			}

			auditPeriods = append(auditPeriods, ap)
		}

		policies = append(policies, AuditPolicyOutput{
			PolicyID:           pid,
			CurrentRollforward: auditPeriods,
		})
	}

	// --- 8. Assemble per-block BlockRollforward ---
	liabilityByKey := groupBlockLiability(liabilityRows)
	blocks := buildBlockRollforwards(assetRows, liabilityByKey)

	summary := fmt.Sprintf(
		"%d policies + %d blocks reconstructed from ClickHouse tracestore",
		len(allPolicyIDs), len(blocks),
	)

	return &AuditOutput{
		RunID:            runID.String(),
		AuditCount:       len(allPolicyIDs),
		Page:             page,
		PageSize:         pageSize,
		TotalPages:       totalPages,
		PolicyFilter:     opts.PolicyID,
		SelectionSummary: summary,
		Policies:         policies,
		Blocks:           blocks,
		CatalogStatus:    catalogStatus,
	}, nil
}

// ── Internal row types ────────────────────────────────────────────────────────

// monthlyPeriodRow is a flat scan of one policy_monthly_period row.
type monthlyPeriodRow struct {
	policyID          string
	blockID           string
	month             uint32
	bomAccountValue   float64
	bomInforce        float64
	premium           float64
	coiCharge         float64
	expenseCharges    float64
	interestCredited  float64
	deathBenefit      float64
	deathClaims       float64
	surrenderValue    float64
	surrenderBenefits float64
	eomAccountValue   float64
	eomInforce        float64
	mortalityRate     float64
	lapseRate         float64
	nlgActive         uint8
	loanBalance       float64
}

// reserveBreakdownRow is one row from policy_reserve_breakdown.
type reserveBreakdownRow struct {
	policyID  string
	month     uint32
	basisName string
	component string
	value     float64
}

// blockAssetRow is one row from block_asset_monthly.
type blockAssetRow struct {
	blockID                  string
	month                    uint32
	couponIncomeBondsMonthly float64
	couponIncomeMBSMonthly   float64
	swapNetIncomeMonthly     float64
	earningBase              float64
	earnedRateMonthly        float64
	portfolioCash            float64
	portfolioBookValue       float64
	portfolioMarketValue     float64
	mtmDelta                 float64
}

// blockLiabilityRow holds aggregated per-block liability fields queried
// directly from policy_monthly_period per (run_id, block_id, month).
// Both policy_monthly_period and block_asset_monthly use 1-based marched
// months (1..N; block_asset_monthly month 0 is the t=0 inception snapshot),
// so liability rows join on the same month number.
type blockLiabilityRow struct {
	blockID                string
	month                  uint32
	totalPremium           float64
	totalDeathClaims       float64
	totalSurrenderBenefits float64
	totalExpenses          float64
	inforceCount           float64
	totalAccountValue      float64
	totalMaturityBenefits  float64
}

// blockLiabilityKey is the lookup key for block liability rows.
type blockLiabilityKey struct {
	blockID string
	month   uint32
}

// policyMonthKey is the lookup key for grouping reserve rows.
type policyMonthKey struct {
	policyID string
	month    uint32
}

// ── Fetch helpers ─────────────────────────────────────────────────────────────

func listTracedPoliciesConn(ctx context.Context, conn chQueryConn, runID uuid.UUID) ([]string, error) {
	rows, err := conn.Query(ctx, `
		SELECT DISTINCT policy_id
		FROM policy_monthly_period
		WHERE run_id = $1
		ORDER BY policy_id
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query policy_monthly_period for distinct policies: %w", err)
	}
	defer rows.Close()

	var out []string
	for rows.Next() {
		var pid string
		if err := rows.Scan(&pid); err != nil {
			return nil, fmt.Errorf("scan policy_id: %w", err)
		}
		out = append(out, pid)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate policy_monthly_period rows: %w", err)
	}
	return out, nil
}

// fetchMonthlyPeriodsForPolicies runs a single bounded query to fetch monthly
// periods for the given policy slice, matching policy_monthly_period's
// ORDER BY (run_id, policy_id, month) sorting key prefix.
func fetchMonthlyPeriodsForPolicies(ctx context.Context, conn chQueryConn, runID uuid.UUID, policyIDs []string) ([]monthlyPeriodRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT
			policy_id, block_id, month,
			bom_account_value, bom_inforce,
			premium, coi_charge, expense_charges, interest_credited,
			death_benefit, death_claims, surrender_value, surrender_benefits,
			eom_account_value, eom_inforce,
			mortality_rate, lapse_rate,
			nlg_active, loan_balance
		FROM policy_monthly_period
		WHERE run_id = $1 AND policy_id IN ($2)
		ORDER BY policy_id, month
	`, runID, policyIDs)
	if err != nil {
		return nil, fmt.Errorf("query policy_monthly_period: %w", err)
	}
	defer rows.Close()

	var out []monthlyPeriodRow
	for rows.Next() {
		var r monthlyPeriodRow
		if err := rows.Scan(
			&r.policyID, &r.blockID, &r.month,
			&r.bomAccountValue, &r.bomInforce,
			&r.premium, &r.coiCharge, &r.expenseCharges, &r.interestCredited,
			&r.deathBenefit, &r.deathClaims, &r.surrenderValue, &r.surrenderBenefits,
			&r.eomAccountValue, &r.eomInforce,
			&r.mortalityRate, &r.lapseRate,
			&r.nlgActive, &r.loanBalance,
		); err != nil {
			return nil, fmt.Errorf("scan monthly_period row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate monthly_period rows: %w", err)
	}
	return out, nil
}

// fetchReserveBreakdownsForPolicies fetches policy_reserve_breakdown rows for
// the bounded policy slice on the current audit page.
func fetchReserveBreakdownsForPolicies(ctx context.Context, conn chQueryConn, runID uuid.UUID, policyIDs []string) ([]reserveBreakdownRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT policy_id, month, basis_name, component, value
		FROM policy_reserve_breakdown
		WHERE run_id = $1 AND policy_id IN ($2)
		ORDER BY policy_id, month, basis_name, component
	`, runID, policyIDs)
	if err != nil {
		return nil, fmt.Errorf("query policy_reserve_breakdown: %w", err)
	}
	defer rows.Close()

	var out []reserveBreakdownRow
	for rows.Next() {
		var r reserveBreakdownRow
		if err := rows.Scan(&r.policyID, &r.month, &r.basisName, &r.component, &r.value); err != nil {
			return nil, fmt.Errorf("scan reserve_breakdown row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate reserve_breakdown rows: %w", err)
	}
	return out, nil
}

// fetchBlockAssets fetches all block_asset_monthly rows for the run.
func fetchBlockAssets(ctx context.Context, conn chQueryConn, runID uuid.UUID) ([]blockAssetRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT
			block_id, month,
			coupon_income_bonds_monthly, coupon_income_mbs_monthly,
			swap_net_income_monthly, earning_base, earned_rate_monthly,
			portfolio_cash, portfolio_book_value, portfolio_market_value, mtm_delta
		FROM block_asset_monthly
		WHERE run_id = $1
		ORDER BY block_id, month
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query block_asset_monthly: %w", err)
	}
	defer rows.Close()

	var out []blockAssetRow
	for rows.Next() {
		var r blockAssetRow
		if err := rows.Scan(
			&r.blockID, &r.month,
			&r.couponIncomeBondsMonthly, &r.couponIncomeMBSMonthly,
			&r.swapNetIncomeMonthly, &r.earningBase, &r.earnedRateMonthly,
			&r.portfolioCash, &r.portfolioBookValue, &r.portfolioMarketValue, &r.mtmDelta,
		); err != nil {
			return nil, fmt.Errorf("scan block_asset_monthly row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block_asset_monthly rows: %w", err)
	}
	return out, nil
}

// fetchBlockLiability fetches all block-level liability aggregates for a run
// in a single pass over policy_monthly_period.
//
// Previously this queried v_block_liability_monthly AND then scanned
// policy_monthly_period a second time for eom_account_value and
// maturity_benefit (silently zeroing them on error). Grouping
// policy_monthly_period directly computes all seven aggregates in one query
// with identical semantics (including sample_rate < 1.0 audit subsets) and
// propagates query errors loudly.
func fetchBlockLiability(ctx context.Context, conn chQueryConn, runID uuid.UUID) ([]blockLiabilityRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT
			block_id,
			month,
			sum(premium)            AS total_premium,
			sum(death_claims)       AS total_death_claims,
			sum(surrender_benefits) AS total_surrender_benefits,
			sum(expense_charges)    AS total_expenses,
			sum(eom_inforce)        AS inforce_count,
			sum(eom_account_value)  AS total_account_value,
			sum(maturity_benefit)   AS total_maturity_benefits
		FROM policy_monthly_period
		WHERE run_id = $1
		GROUP BY block_id, month
		ORDER BY block_id, month
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query policy_monthly_period for block liability: %w", err)
	}
	defer rows.Close()

	var out []blockLiabilityRow
	for rows.Next() {
		var r blockLiabilityRow
		if err := rows.Scan(
			&r.blockID, &r.month,
			&r.totalPremium, &r.totalDeathClaims,
			&r.totalSurrenderBenefits, &r.totalExpenses,
			&r.inforceCount, &r.totalAccountValue, &r.totalMaturityBenefits,
		); err != nil {
			return nil, fmt.Errorf("scan block liability row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block liability rows: %w", err)
	}
	return out, nil
}

// lookupEngineVersion reads the engine_version for a run from
// policy_calculation_trace. Returns ("", nil) when the table doesn't exist or
// has no rows for this run — callers treat that as catalog-absent.
func lookupEngineVersion(ctx context.Context, conn chQueryConn, runID uuid.UUID) (string, error) {
	if conn == nil {
		return "", nil
	}
	var version string
	err := conn.QueryRow(ctx, `
		SELECT engine_version
		FROM policy_calculation_trace
		WHERE run_id = $1
		LIMIT 1
	`, runID).Scan(&version)
	if err != nil {
		if !errors.Is(err, sql.ErrNoRows) {
			slog.Warn("lookupEngineVersion: query failed (non-fatal)",
				"run_id", runID, "error", err)
		}
		return "", nil
	}
	return version, nil
}

// ── Assembly helpers ──────────────────────────────────────────────────────────

// groupMonthlyPeriods groups rows by policy_id, preserving per-policy ordering.
func groupMonthlyPeriods(rows []monthlyPeriodRow) map[string][]monthlyPeriodRow {
	m := make(map[string][]monthlyPeriodRow)
	for _, r := range rows {
		m[r.policyID] = append(m[r.policyID], r)
	}
	return m
}

// groupReservesByPolicyMonth groups reserve rows by (policy_id, month).
func groupReservesByPolicyMonth(rows []reserveBreakdownRow) map[policyMonthKey][]reserveBreakdownRow {
	m := make(map[policyMonthKey][]reserveBreakdownRow)
	for _, r := range rows {
		key := policyMonthKey{policyID: r.policyID, month: r.month}
		m[key] = append(m[key], r)
	}
	return m
}

// groupBlockLiability indexes block liability rows by (block_id, month).
func groupBlockLiability(rows []blockLiabilityRow) map[blockLiabilityKey]blockLiabilityRow {
	m := make(map[blockLiabilityKey]blockLiabilityRow)
	for _, r := range rows {
		m[blockLiabilityKey{r.blockID, r.month}] = r
	}
	return m
}

// toAuditMonthlyPeriod converts a flat DB row into an AuditMonthlyPeriod.
// The CgDetail and Reserves fields are populated separately by the caller.
func toAuditMonthlyPeriod(r monthlyPeriodRow) AuditMonthlyPeriod {
	return AuditMonthlyPeriod{
		Month:             r.month,
		BomAccountValue:   r.bomAccountValue,
		BomInforce:        r.bomInforce,
		Premium:           r.premium,
		CoiCharge:         r.coiCharge,
		ExpenseCharges:    r.expenseCharges,
		InterestCredited:  r.interestCredited,
		DeathBenefit:      r.deathBenefit,
		DeathClaims:       r.deathClaims,
		SurrenderValue:    r.surrenderValue,
		SurrenderBenefits: r.surrenderBenefits,
		EomAccountValue:   r.eomAccountValue,
		EomInforce:        r.eomInforce,
		MortalityRate:     r.mortalityRate,
		LapseRate:         r.lapseRate,
		NlgActive:         r.nlgActive != 0,
		LoanBalance:       r.loanBalance,
	}
}

// buildReserveBreakdowns assembles the per-valuation-basis AuditReserveBreakdown
// map for one (policy, month) from the reserve breakdown rows.
//
// Rows with basis_name = "cg_detail" are excluded (handled by buildCgDetail).
func buildReserveBreakdowns(rows []reserveBreakdownRow) map[string]AuditReserveBreakdown {
	out := make(map[string]AuditReserveBreakdown)
	for _, r := range rows {
		if r.basisName == "cg_detail" {
			continue // handled by buildCgDetail
		}
		entry := out[r.basisName]
		switch r.component {
		case "nsl":
			entry.Nsl = r.value
		case "total":
			// "total" is the per-basis aggregate written by build_reserve_component_rows.
			// Map it to NSL as the canonical top-level value — matches how
			// Surface the reserve total (nsl) for every basis present.
			entry.Nsl = r.value
		case "subtotal":
			entry.Subtotal = r.value
		case "floored":
			entry.Floored = r.value
		case "crvm":
			entry.Crvm = r.value
		case "prospective":
			entry.Prospective = r.value
		case "adequacy_ratio":
			entry.AdequacyRatio = r.value
		case "deficiency":
			entry.Deficiency = r.value
		case "offset_total":
			entry.OffsetTotal = r.value
		case "reported":
			v := r.value
			entry.Reported = &v
		}
		out[r.basisName] = entry
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

// buildCgDetail reconstructs a CgBucketDetail from rows where basis_name = "cg_detail".
// Returns nil when no CG rows are present (non-GUL product or CG not triggered).
func buildCgDetail(rows []reserveBreakdownRow) *CgBucketDetail {
	var hasCg bool
	d := &CgBucketDetail{}
	for _, r := range rows {
		if r.basisName != "cg_detail" {
			continue
		}
		hasCg = true
		switch r.component {
		case "bom_cg1":
			d.BomCg1 = r.value
		case "bom_cg2":
			d.BomCg2 = r.value
		case "bom_cg3":
			d.BomCg3 = r.value
		case "bom_cg_total":
			d.BomCgTotal = r.value
		case "gross_premium":
			d.GrossPremium = r.value
		case "net_premium":
			d.NetPremium = r.value
		case "admin_fee":
			d.AdminFee = r.value
		case "expense_charge":
			d.ExpenseCharge = r.value
		case "cg_coi_rate":
			d.CgCoiRate = r.value
		case "cg_naar":
			d.CgNaar = r.value
		case "cg_coi_charge":
			d.CgCoiCharge = r.value
		case "total_charges":
			d.TotalCharges = r.value
		case "charges_from_cg3":
			d.ChargesFromCg3 = r.value
		case "charges_from_cg2":
			d.ChargesFromCg2 = r.value
		case "charges_from_cg1":
			d.ChargesFromCg1 = r.value
		case "cg1_interest":
			d.Cg1Interest = r.value
		case "cg2_interest":
			d.Cg2Interest = r.value
		case "cg3_interest":
			d.Cg3Interest = r.value
		case "annual_charge":
			d.AnnualCharge = r.value
		case "eom_cg1":
			d.EomCg1 = r.value
		case "eom_cg2":
			d.EomCg2 = r.value
		case "eom_cg3":
			d.EomCg3 = r.value
		case "eom_cg_total":
			d.EomCgTotal = r.value
		case "nlg_test_performed":
			d.NlgTestPerformed = r.value >= 0.5
		case "nlg_test_passed":
			d.NlgTestPassed = r.value >= 0.5
		case "cg_detail_present":
			// Sentinel row — presence means CG detail was written; value ignored.
		default:
			// premium_routed_to_CG1/CG2/CG3 indicators and coi_table indicators:
			// decode the indicator rows back into the string fields.
			switch {
			case len(r.component) > len("premium_routed_to_") &&
				r.component[:len("premium_routed_to_")] == "premium_routed_to_" &&
				r.value >= 0.5:
				d.PremiumRoutedTo = r.component[len("premium_routed_to_"):]
			case r.component == "coi_table_a_used" && r.value >= 0.5:
				d.CoiTableUsed = "A"
			case r.component == "coi_table_b_used" && r.value >= 0.5:
				d.CoiTableUsed = "B"
			}
		}
	}
	if !hasCg {
		return nil
	}
	return d
}

// buildBlockRollforwards assembles BlockRollforward values from block_asset_monthly
// rows merged with block liability aggregates, grouped by block_id and sorted by month.
//
// Month numbering offset: block_asset_monthly uses 0-based months (month=0 is the
// first projection period), while policy_monthly_period (the source of the liability
// aggregates) uses 1-based months (month=1 is the first period). When looking up a
// block_asset row at month M, the corresponding liability row is keyed at month M+1.
//
// liabilityByKey supplies TotalPremium, TotalDeathClaims, TotalSurrenderBenefits,
// TotalExpenses, InforceCount, and TotalAccountValue for each (block_id, month)
// in policy_monthly_period 1-based month space. When an asset row has no matching
// liability row, liability fields default to zero.
//
// NetCashFlow is not available from the tracestore tables (it is an asset-model
// output, not derivable from per-policy sums) and is left at zero — the
// equivalence test normalizes it away on both sides.
func buildBlockRollforwards(rows []blockAssetRow, liabilityByKey map[blockLiabilityKey]blockLiabilityRow) []BlockRollforward {
	if len(rows) == 0 {
		return nil
	}

	// Group by block_id.
	byBlock := make(map[string][]blockAssetRow)
	for _, r := range rows {
		byBlock[r.blockID] = append(byBlock[r.blockID], r)
	}

	blockIDs := make([]string, 0, len(byBlock))
	for bid := range byBlock {
		blockIDs = append(blockIDs, bid)
	}
	sort.Strings(blockIDs)

	blocks := make([]BlockRollforward, 0, len(blockIDs))
	for _, bid := range blockIDs {
		assetRows := byBlock[bid]
		// rows are already ordered by month from the query
		periods := make([]BlockMonthlyRow, 0, len(assetRows))
		for _, r := range assetRows {
			// Month conventions (workbook-reserve-validation PR-4 fix):
			// since alm-time-zero (H1, engine PR #150, 2026-07-10) the ALM
			// emits month 0 as the t=0 INCEPTION valuation (no march) and
			// months 1..N as the marched months — the same 1-based labels
			// as policy_monthly_period and the JSONL block trace. The JSONL
			// trace (the durable audit reference) carries months 1..N only,
			// so the inception row is skipped here and liability merges at
			// the SAME month. (The previous `month + 1` merge matched the
			// pre-#150 0-based emission; applied to post-#150 data it
			// shifted every liability aggregate one month late — the
			// "TotalExpenses m1 = the m2 value" finding.) Pre-#150 runs in
			// ClickHouse keep 0-based labels; viewing one through this path
			// renders its first month as inception — acceptable for
			// dev-era runs, which also predate the audit-source cutover.
			if r.month == 0 {
				continue
			}
			row := BlockMonthlyRow{
				Month:                    r.month,
				CouponIncomeBondsMonthly: r.couponIncomeBondsMonthly,
				CouponIncomeMBSMonthly:   r.couponIncomeMBSMonthly,
				SwapNetIncomeMonthly:     r.swapNetIncomeMonthly,
				EarningBase:              r.earningBase,
				EarnedRateMonthly:        r.earnedRateMonthly,
				PortfolioCash:            r.portfolioCash,
				PortfolioBookValue:       r.portfolioBookValue,
				PortfolioMarketValue:     r.portfolioMarketValue,
				MTMDelta:                 r.mtmDelta,
			}
			if lb, ok := liabilityByKey[blockLiabilityKey{bid, r.month}]; ok {
				row.TotalPremium = lb.totalPremium
				row.TotalDeathClaims = lb.totalDeathClaims
				row.TotalSurrenderBenefits = lb.totalSurrenderBenefits
				row.TotalMaturityBenefits = lb.totalMaturityBenefits
				row.TotalExpenses = lb.totalExpenses
				row.InforceCount = lb.inforceCount
				row.TotalAccountValue = lb.totalAccountValue
				// NetCashFlow is not in any tracestore table — left at zero.
				// The equivalence test normalizes both sides to zero for this field.
			}
			periods = append(periods, row)
		}
		blocks = append(blocks, BlockRollforward{BlockID: bid, Periods: periods})
	}
	return blocks
}
