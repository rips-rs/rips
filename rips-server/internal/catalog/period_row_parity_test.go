package catalog

import (
	"context"
	"fmt"
	"math"
	"path/filepath"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"testing"

	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"
)

func loadClickhouseTableContracts(t *testing.T) *ClickhouseTableContracts {
	t.Helper()
	bin := findRipsEngineBinary(t)
	dataDir := filepath.Join(repoRootForCatalogTests(), "starter", "data")
	cat, err := LoadCatalog(context.Background(), bin, dataDir, t.TempDir())
	if err != nil {
		t.Fatalf("LoadCatalog: %v", err)
	}
	if cat.ClickhouseTables == nil {
		t.Fatal("rips-engine inspect omitted clickhouse_tables contract")
	}
	if len(cat.ClickhouseTables.PolicyMonthlyPeriod) == 0 || len(cat.ClickhouseTables.BlockReserveMonthly) == 0 {
		t.Fatalf("empty clickhouse_tables contract: pmp=%d br=%d",
			len(cat.ClickhouseTables.PolicyMonthlyPeriod), len(cat.ClickhouseTables.BlockReserveMonthly))
	}
	return cat.ClickhouseTables
}

func contractByName(t *testing.T, cols []ClickhouseColumnContract, table string) map[string]ClickhouseColumnContract {
	t.Helper()
	out := make(map[string]ClickhouseColumnContract, len(cols))
	for _, c := range cols {
		if _, dup := out[c.Name]; dup {
			t.Fatalf("duplicate column %q in Rust %s contract", c.Name, table)
		}
		out[c.Name] = c
	}
	return out
}

func parseExecutedSelectCols(t *testing.T, sql, table string) []string {
	t.Helper()
	re := regexp.MustCompile(`(?s)\bSELECT\s+(.*?)\s+FROM\s+` + regexp.QuoteMeta(table) + `\b`)
	m := re.FindStringSubmatch(sql)
	if m == nil {
		t.Fatalf("could not parse SELECT columns for table %s from query:\n%s", table, sql)
	}
	var cols []string
	var cur strings.Builder
	depth := 0
	flush := func() {
		tok := strings.Join(strings.Fields(cur.String()), " ")
		cur.Reset()
		if tok != "" {
			cols = append(cols, tok)
		}
	}
	for _, r := range m[1] {
		switch r {
		case '(':
			depth++
			cur.WriteRune(r)
		case ')':
			depth--
			cur.WriteRune(r)
		case ',':
			if depth == 0 {
				flush()
				continue
			}
			cur.WriteRune(r)
		default:
			cur.WriteRune(r)
		}
	}
	flush()
	if len(cols) == 0 {
		t.Fatalf("parsed 0 SELECT columns for table %s", table)
	}
	return cols
}

func assertGoTypeMatchesCH(t *testing.T, table, col string, goType reflect.Type, ch ClickhouseColumnContract) {
	t.Helper()
	var wantKind reflect.Kind
	switch ch.CHType {
	case "Float64":
		wantKind = reflect.Float64
	case "UInt32":
		wantKind = reflect.Uint32
	case "UInt8":
		wantKind = reflect.Uint8
	case "String", "LowCardinality(String)":
		wantKind = reflect.String
	default:
		t.Fatalf("%s.%s: unsupported CHType %q for flat Go scan", table, col, ch.CHType)
	}
	if ch.Nullable {
		t.Errorf("%s.%s: contract marks nullable=true, Go field type is non-nullable %s", table, col, goType)
	}
	if goType.Kind() != wantKind {
		t.Errorf("%s.%s: Go type %s does not match ClickHouse type %s", table, col, goType, ch.CHType)
	}
}

func assertDistinctSentinels(t *testing.T, vals []any) {
	t.Helper()
	seen := make(map[string]int, len(vals))
	for i, v := range vals {
		k := fmt.Sprintf("%T:%v", v, v)
		if prev, dup := seen[k]; dup {
			t.Fatalf("sentinel collision between pos %d and pos %d (%s)", prev, i, k)
		}
		seen[k] = i
	}
}

func approxEqual(a, b float64) bool {
	return math.Abs(a-b) <= 1e-12*(1.0+math.Abs(a)+math.Abs(b))
}

// TestPolicyMonthlyPeriodRustGoContractParity validates trace_clickhouse.go's
// live SELECT query, field types, unit bases, explicit accounting links, and
// exclusions against the contract exported by `rips-engine inspect` — and feeds
// distinctive sentinel values through the real Go scanner so swapping any two
// same-typed columns fails loudly (#854).
func TestPolicyMonthlyPeriodRustGoContractParity(t *testing.T) {
	contracts := loadClickhouseTableContracts(t)
	rustMap := contractByName(t, contracts.PolicyMonthlyPeriod, "policy_monthly_period")

	// Verify explicit accounting direction and counterpart metadata on key flow columns.
	wantAcct := map[string][]ColumnAccountingRef{
		"premium": {
			{Item: "first_year_premium", Direction: "income", Counterpart: "cash"},
			{Item: "renewal_premium", Direction: "income", Counterpart: "cash"},
		},
		"coi_charge":   {{Item: "coi_charge", Direction: "income", Counterpart: "policy_liability"}},
		"death_claims": {{Item: "death_claims", Direction: "outgo", Counterpart: "cash"}},
	}
	for col, want := range wantAcct {
		c, ok := rustMap[col]
		if !ok {
			t.Fatalf("missing contract column %q", col)
		}
		if !reflect.DeepEqual(c.Accounting, want) {
			t.Errorf("%s accounting = %+v, want %+v", col, c.Accounting, want)
		}
	}
	if len(rustMap["bom_account_value"].Accounting) != 0 {
		t.Errorf("bom_account_value must have no accounting entries, got %+v", rustMap["bom_account_value"].Accounting)
	}

	// Verify explicit pool-vs-contract unit basis for key columns used by Go.
	wantUnits := map[string]string{
		"premium":         "pool",
		"expense_charges": "pool",
		"coi_charge":      "pool",
		"premium_refund":  "pool",
		"bom_inforce":     "rate_or_fraction",
		"death_benefit":   "contract",
	}
	for col, want := range wantUnits {
		if got := rustMap[col].UnitBasis; got != want {
			t.Errorf("%s unit_basis = %q, want %q", col, got, want)
		}
	}

	// Columns on ClickhouseMonthlyPeriod intentionally not projected into the
	// Stage 3 flat tracePeriodRow (each entry must explain why).
	excludedCols := map[string]string{
		"run_id":                               "query filter key",
		"policy_id":                            "query filter key",
		"block_id":                             "block grouping key, not a per-month calculation value",
		"premium_refund":                       "pool-level CH column collides with per-contract trace key",
		"expenses_by_category":                 "ClickHouse Map column",
		"commissions_by_category":              "ClickHouse Map column",
		"acquisition_expense":                  "company-level expense attribution (migration 20)",
		"maintenance_expense":                  "company-level expense attribution (migration 20)",
		"lapse_prevention_gap":                 "uncapped shortfall detail (migration 20)",
		"premium_suspended_share":              "premium suspension fraction (migration 20)",
		"coi_charge_shortfall":                 "uncollectable charges detail (migration 31)",
		"expense_charges_shortfall":            "uncollectable charges detail (migration 31)",
		"uncollectable_charges":                "uncollectable charges pot (migration 31)",
		"uncollectable_charges_collected":      "uncollectable charges recovery (migration 31)",
		"gmdb_fee":                             "VA GMDB rider fee (spec/glwb-rider)",
		"glwb_fee":                             "VA GLWB rider fee (spec/glwb-rider)",
		"glwb_payment":                         "VA GLWB benefit payment (spec/glwb-rider)",
		"gmab_fee":                             "VA GMAB rider fee (migration 40, spec/va-rider-extensions)",
		"gmmb_fee":                             "VA GMMB rider fee (migration 40, spec/va-rider-extensions)",
		"gmib_fee":                             "VA GMIB rider fee (migration 41, spec/va-rider-extensions)",
		"gmab_topup":                           "VA GMAB maturity top-up (migration 40, spec/va-rider-extensions)",
		"gmib_payment":                         "VA GMIB living-benefit payout (migration 41, spec/va-rider-extensions)",
		"av_released_at_maturity":              "VA AV released at maturity (migration 40, spec/va-rider-extensions)",
		"premium_from_fund":                    "ISWL premium offset (migration 32)",
		"guaranteed_cash_value":                "ISWL GCV (migration 32)",
		"premium_to_fund":                      "ISWL fund ledger leg (migration 33)",
		"uncollected_fund_charges":             "ISWL fund ledger leg (migration 33)",
		"dividend_paid_cash":                   "par WL dividend detail (migration 34)",
		"dividend_to_deposit":                  "par WL dividend detail (migration 34)",
		"dividend_to_pua":                      "par WL dividend detail (migration 34)",
		"dividend_to_oyt":                      "par WL dividend detail (migration 34)",
		"deposit_paid":                         "par WL dividend detail (migration 34)",
		"par_wl_dividend_cash_at_anniversary":  "par WL detail (migration 34)",
		"par_wl_dividend_at_death":             "par WL detail (migration 34)",
		"par_wl_dividend_at_maturity":          "par WL detail (migration 34)",
		"par_wl_dividend_to_premium_reduction": "par WL detail (migration 34)",
		"par_wl_dividend_to_accumulate":        "par WL detail (migration 34)",
		"par_wl_deposit_paid_at_death":         "par WL detail (migration 34)",
		"par_wl_deposit_paid_at_lapse":         "par WL detail (migration 34)",
		"par_wl_deposit_paid_at_maturity":      "par WL detail (migration 34)",
		"par_wl_pua_face_bought":               "par WL detail (migration 34)",
		"par_wl_oyt_bought":                    "par WL detail (migration 34)",
		"par_wl_interest_component":            "par WL detail (migration 34)",
		"par_wl_mortality_component":           "par WL detail (migration 34)",
		"par_wl_expense_component":             "par WL detail (migration 34)",
		"par_wl_interest_component_floored":    "par WL detail (migration 34)",
		"par_wl_mortality_component_floored":   "par WL detail (migration 34)",
		"par_wl_expense_component_floored":     "par WL detail (migration 34)",
		"par_wl_expected_expense":              "par WL detail (migration 34)",
		"par_wl_scale_interest_rate":           "par WL detail (migration 34)",
		"par_wl_scale_expense_per_unit":        "par WL detail (migration 34)",
		"par_wl_pua_face_in_force":             "par WL detail (migration 34)",
		"par_wl_pua_cash_value":                "par WL detail (migration 34)",
		"par_wl_oyt_in_force":                  "par WL detail (migration 34)",
		"par_wl_reserve_pua":                   "par WL detail (migration 34)",
		"par_wl_reserve_oyt":                   "par WL detail (migration 34)",
		"par_wl_dividend_liability":            "par WL detail (migration 34)",
		"loan_released_at_death":               "WL policy loan detail (migration 35)",
		"loan_released_at_surrender":           "WL policy loan detail (migration 35)",
		"loan_released_at_maturity":            "WL policy loan detail (migration 35)",
		"loan_loss":                            "WL policy loan detail (migration 35)",
		"loan_principal":                       "WL policy loan detail (migration 35)",
		"loan_capitalised_interest":            "WL policy loan detail (migration 35)",
		"loan_accrued_interest":                "WL policy loan detail (migration 35)",
		"loan_value":                           "WL policy loan detail (migration 35)",
		"loan_target":                          "WL policy loan detail (migration 35)",
		"loan_overloan_surrender_benefit":      "WL policy loan detail (migration 35)",
	}

	var (
		capturedCols []string
		sentinels    []any
		expectedByF  = make(map[string]float64)
		monthVal     = uint32(17)
		bomInforce   = 2.5
	)
	conn := &fakeAuditCHConn{
		queryFn: func(q string, _ []any) (driver.Rows, error) {
			capturedCols = parseExecutedSelectCols(t, q, "policy_monthly_period")
			row := make([]any, len(capturedCols))
			flagSeq := []uint8{11, 22, 33}
			flagIdx := 0
			for i, col := range capturedCols {
				ch, ok := rustMap[col]
				if !ok {
					t.Fatalf("Go trace_clickhouse.go selects %q, absent from Rust contract", col)
				}
				switch ch.CHType {
				case "UInt32":
					row[i] = monthVal
				case "UInt8":
					v := flagSeq[flagIdx%len(flagSeq)]
					flagIdx++
					row[i] = v
					expectedByF[col] = float64(v)
				case "Float64":
					v := 1000.0 + float64(i)*37.25
					if col == "bom_inforce" {
						v = bomInforce
					}
					row[i] = v
					recName := col
					if col == "lapse_rate" {
						recName = "lapse_rate_effective"
					}
					expectedByF[recName] = v
				default:
					t.Fatalf("unexpected CHType %q for %s", ch.CHType, col)
				}
			}
			assertDistinctSentinels(t, row)
			sentinels = row
			return &fakeCHRows{rows: [][]any{row}}, nil
		},
	}

	recs, err := fetchPolicyMonthlyPeriodRecords(context.Background(), conn, uuid.New(), "P-SENTINEL", nil)
	if err != nil {
		t.Fatalf("fetchPolicyMonthlyPeriodRecords: %v", err)
	}

	rowType := reflect.TypeOf(tracePeriodRow{})
	if rowType.NumField() != len(capturedCols) {
		t.Fatalf("tracePeriodRow has %d fields but live SELECT has %d columns", rowType.NumField(), len(capturedCols))
	}

	goSet := make(map[string]bool, len(capturedCols))
	for i, col := range capturedCols {
		if goSet[col] {
			t.Errorf("duplicate column %q in live trace SELECT", col)
		}
		goSet[col] = true
		assertGoTypeMatchesCH(t, "policy_monthly_period", col, rowType.Field(i).Type, rustMap[col])
	}

	var unaccounted []string
	for col := range rustMap {
		if !goSet[col] && excludedCols[col] == "" {
			unaccounted = append(unaccounted, col)
		}
	}
	sort.Strings(unaccounted)
	if len(unaccounted) > 0 {
		t.Errorf("ClickhouseMonthlyPeriod columns unaccounted for in trace_clickhouse.go: %v", unaccounted)
	}
	for col := range excludedCols {
		if _, exists := rustMap[col]; !exists {
			t.Errorf("stale excludedCols entry %q not in Rust contract", col)
		}
		if goSet[col] {
			t.Errorf("excludedCols entry %q is now selected by trace_clickhouse.go", col)
		}
	}

	// Verify every sentinel emerged under the exact right CalculationRecord name.
	expectedByF["premium_per_contract"] = expectedByF["premium"] / bomInforce
	expectedByF["expense_charge_per_contract"] = expectedByF["expense_charges"] / bomInforce
	expectedByF["coi_charge_per_contract"] = expectedByF["coi_charge"] / bomInforce

	gotByF := make(map[string]CalculationRecord, len(recs))
	for _, r := range recs {
		gotByF[r.Field] = r
		if r.Month != monthVal {
			t.Errorf("%s: month=%d, want %d", r.Field, r.Month, monthVal)
		}
	}
	for field, want := range expectedByF {
		rec, ok := gotByF[field]
		if !ok {
			t.Errorf("missing emitted CalculationRecord %q (sentinels=%d)", field, len(sentinels))
			continue
		}
		if !approxEqual(rec.Value, want) {
			t.Errorf("field %q scanned value %v != sentinel %v (column swap?)", field, rec.Value, want)
		}
	}
}

// TestAuditMonthlyPeriodScannerSentinelAndContractParity exercises both
// fetchMonthlyPeriodsForPolicies and fetchBlockLiability against Rust's
// exported policy_monthly_period contract using column-name-keyed sentinels
// so swapping any two same-typed columns in SQL SELECT or rows.Scan fails loudly.
func TestAuditMonthlyPeriodScannerSentinelAndContractParity(t *testing.T) {
	contracts := loadClickhouseTableContracts(t)
	rustMap := contractByName(t, contracts.PolicyMonthlyPeriod, "policy_monthly_period")

	// 1. fetchMonthlyPeriodsForPolicies — fixed name-keyed sentinels.
	mpSentinels := map[string]any{
		"policy_id":          "P-SENTINEL",
		"block_id":           "BLK-SENTINEL",
		"month":              uint32(19),
		"bom_account_value":  2001.25,
		"bom_inforce":        2002.5,
		"premium":            2003.75,
		"coi_charge":         2004.125,
		"expense_charges":    2005.25,
		"interest_credited":  2006.5,
		"death_benefit":      2007.75,
		"death_claims":       2008.125,
		"surrender_value":    2009.25,
		"surrender_benefits": 2010.5,
		"eom_account_value":  2011.75,
		"eom_inforce":        2012.125,
		"mortality_rate":     2013.25,
		"lapse_rate":         2014.5,
		"nlg_active":         uint8(7),
		"loan_balance":       2015.75,
	}
	var mpCols []string
	mpConn := &fakeAuditCHConn{
		queryFn: func(q string, _ []any) (driver.Rows, error) {
			mpCols = parseExecutedSelectCols(t, q, "policy_monthly_period")
			row := make([]any, len(mpCols))
			for i, col := range mpCols {
				if _, ok := rustMap[col]; !ok {
					t.Fatalf("audit fetchMonthlyPeriodsForPolicies selects unknown column %q", col)
				}
				v, ok := mpSentinels[col]
				if !ok {
					t.Fatalf("audit fetchMonthlyPeriodsForPolicies selects unexpected column %q without sentinel", col)
				}
				row[i] = v
			}
			assertDistinctSentinels(t, row)
			return &fakeCHRows{rows: [][]any{row}}, nil
		},
	}
	mpRows, err := fetchMonthlyPeriodsForPolicies(context.Background(), mpConn, uuid.New(), []string{"P-SENTINEL"})
	if err != nil {
		t.Fatalf("fetchMonthlyPeriodsForPolicies: %v", err)
	}
	if len(mpRows) != 1 {
		t.Fatalf("got %d rows, want 1", len(mpRows))
	}
	mpType := reflect.TypeOf(monthlyPeriodRow{})
	if mpType.NumField() != len(mpCols) {
		t.Fatalf("monthlyPeriodRow has %d fields, SELECT has %d", mpType.NumField(), len(mpCols))
	}
	for i, col := range mpCols {
		assertGoTypeMatchesCH(t, "policy_monthly_period", col, mpType.Field(i).Type, rustMap[col])
	}
	wantMP := monthlyPeriodRow{
		policyID:          "P-SENTINEL",
		blockID:           "BLK-SENTINEL",
		month:             19,
		bomAccountValue:   2001.25,
		bomInforce:        2002.5,
		premium:           2003.75,
		coiCharge:         2004.125,
		expenseCharges:    2005.25,
		interestCredited:  2006.5,
		deathBenefit:      2007.75,
		deathClaims:       2008.125,
		surrenderValue:    2009.25,
		surrenderBenefits: 2010.5,
		eomAccountValue:   2011.75,
		eomInforce:        2012.125,
		mortalityRate:     2013.25,
		lapseRate:         2014.5,
		nlgActive:         7,
		loanBalance:       2015.75,
	}
	if mpRows[0] != wantMP {
		t.Errorf("audit monthlyPeriodRow mismatch:\n got:  %+v\n want: %+v", mpRows[0], wantMP)
	}

	// 2. fetchBlockLiability — fixed column-name-keyed sentinels.
	blSentinels := map[string]any{
		"block_id":           "BLK-LIABILITY",
		"month":              uint32(23),
		"premium":            3001.25,
		"death_claims":       3002.5,
		"surrender_benefits": 3003.75,
		"expense_charges":    3004.125,
		"eom_inforce":        3005.25,
		"eom_account_value":  3006.5,
		"maturity_benefit":   3007.75,
	}
	sumRe := regexp.MustCompile(`^sum\(([a-zA-Z0-9_]+)\)\s+AS\s+[a-zA-Z0-9_]+$`)
	blConn := &fakeAuditCHConn{
		queryFn: func(q string, _ []any) (driver.Rows, error) {
			exprs := parseExecutedSelectCols(t, q, "policy_monthly_period")
			row := make([]any, len(exprs))
			for i, expr := range exprs {
				col := expr
				if m := sumRe.FindStringSubmatch(expr); m != nil {
					col = m[1]
				}
				ch, ok := rustMap[col]
				if !ok {
					t.Fatalf("fetchBlockLiability references unknown column %q (expr %q)", col, expr)
				}
				if ch.Nullable {
					t.Errorf("fetchBlockLiability column %q unexpectedly nullable", col)
				}
				if ch.CHType == "Float64" && ch.UnitBasis != "pool" && ch.UnitBasis != "rate_or_fraction" {
					t.Errorf("fetchBlockLiability sums non-summable column %q (unit_basis=%q)", col, ch.UnitBasis)
				}
				v, ok := blSentinels[col]
				if !ok {
					t.Fatalf("fetchBlockLiability references unexpected column %q without sentinel", col)
				}
				row[i] = v
			}
			assertDistinctSentinels(t, row)
			return &fakeCHRows{rows: [][]any{row}}, nil
		},
	}
	blRows, err := fetchBlockLiability(context.Background(), blConn, uuid.New())
	if err != nil {
		t.Fatalf("fetchBlockLiability: %v", err)
	}
	if len(blRows) != 1 {
		t.Fatalf("got %d blockLiability rows, want 1", len(blRows))
	}
	wantBL := blockLiabilityRow{
		blockID:                "BLK-LIABILITY",
		month:                  23,
		totalPremium:           3001.25,
		totalDeathClaims:       3002.5,
		totalSurrenderBenefits: 3003.75,
		totalExpenses:          3004.125,
		inforceCount:           3005.25,
		totalAccountValue:      3006.5,
		totalMaturityBenefits:  3007.75,
	}
	if blRows[0] != wantBL {
		t.Errorf("blockLiabilityRow mismatch:\n got:  %+v\n want: %+v", blRows[0], wantBL)
	}
}

// TestBlockReserveMonthlyRustGoContractParity validates block_reserve.go's
// referenced columns against Rust's exported block_reserve_monthly contract and
// maps live SQL SELECT expressions to 4-row sentinels with orthogonal one-hot
// boolean vectors so swapping any two columns or flags fails loudly.
func TestBlockReserveMonthlyRustGoContractParity(t *testing.T) {
	contracts := loadClickhouseTableContracts(t)
	rustMap := contractByName(t, contracts.BlockReserveMonthly, "block_reserve_monthly")

	goReferenced := []string{
		"run_id", "basis_name", "month", "reserve", "release",
		"accrual", "true_up", "source", "model_tier",
	}
	goSet := make(map[string]bool, len(goReferenced))
	for _, col := range goReferenced {
		goSet[col] = true
		ch, ok := rustMap[col]
		if !ok {
			t.Errorf("block_reserve.go references %q, absent from Rust ClickhouseBlockReserve contract", col)
			continue
		}
		if ch.Nullable {
			t.Errorf("block_reserve_monthly.%s unexpectedly nullable", col)
		}
	}
	ignored := map[string]bool{"block_id": true} // summed across blocks
	for col := range rustMap {
		if !goSet[col] && !ignored[col] {
			t.Errorf("Rust ClickhouseBlockReserve column %q is unaccounted for in block_reserve.go", col)
		}
	}

	exprCols := map[string][]any{
		"basis_name":                   {"stat_a", "gaap_b", "tax_c", "econ_d"},
		"month":                        {uint32(5), uint32(6), uint32(7), uint32(8)},
		"sum(reserve)":                 {5001.25, 6002.5, 7003.75, 8004.125},
		"sum(release)":                 {-101.5, -203.0, -304.5, -406.0},
		"sum(accrual)":                 {202.75, 304.25, 405.75, 507.25},
		"sum(true_up)":                 {13.125, -17.5, 21.875, -25.25},
		"max(source = 'fired')":        {uint8(1), uint8(0), uint8(0), uint8(0)},
		"max(source = 'carried')":      {uint8(0), uint8(1), uint8(0), uint8(0)},
		"max(source = 'carried_flat')": {uint8(0), uint8(0), uint8(1), uint8(0)},
		"max(source = 'struck')":       {uint8(0), uint8(0), uint8(0), uint8(1)},
		"if(uniqExact(model_tier) > 1, 'mixed', any(model_tier))": {"full_engine", "simplified_kernel", "mixed", "full_engine"},
	}

	conn := &fakeAuditCHConn{
		queryFn: func(q string, _ []any) (driver.Rows, error) {
			exprs := parseExecutedSelectCols(t, q, "block_reserve_monthly")
			if len(exprs) != len(exprCols) {
				t.Fatalf("block_reserve_monthly SELECT has %d expressions, want %d: %v", len(exprs), len(exprCols), exprs)
			}
			rows := make([][]any, 4)
			for r := range rows {
				rows[r] = make([]any, len(exprs))
			}
			for c, expr := range exprs {
				vals, ok := exprCols[expr]
				if !ok {
					t.Fatalf("unexpected block_reserve_monthly SELECT expression %q", expr)
				}
				for r := 0; r < 4; r++ {
					rows[r][c] = vals[r]
				}
			}
			return &fakeCHRows{rows: rows}, nil
		},
	}

	got, err := fetchBlockReserveMonthlyConn(context.Background(), conn, uuid.New())
	if err != nil {
		t.Fatalf("fetchBlockReserveMonthlyConn: %v", err)
	}
	want := []BlockReserveMonthRow{
		{BasisName: "stat_a", Month: 5, Reserve: 5001.25, Release: -101.5, Accrual: 202.75, TrueUp: 13.125, Fired: true, ModelTier: "full_engine"},
		{BasisName: "gaap_b", Month: 6, Reserve: 6002.5, Release: -203.0, Accrual: 304.25, TrueUp: -17.5, Carried: true, ModelTier: "simplified_kernel"},
		{BasisName: "tax_c", Month: 7, Reserve: 7003.75, Release: -304.5, Accrual: 405.75, TrueUp: 21.875, Held: true, ModelTier: "mixed"},
		{BasisName: "econ_d", Month: 8, Reserve: 8004.125, Release: -406.0, Accrual: 507.25, TrueUp: -25.25, Struck: true, ModelTier: "full_engine"},
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("fetchBlockReserveMonthlyConn:\n got:  %+v\n want: %+v", got, want)
	}
}
