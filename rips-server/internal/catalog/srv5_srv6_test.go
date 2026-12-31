package catalog

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"

	"github.com/ClickHouse/clickhouse-go/v2/lib/column"
	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"
)

type fakeCHRows struct {
	rows [][]any
	idx  int
	err  error
}

func (r *fakeCHRows) Next() bool {
	if r.err != nil || r.idx >= len(r.rows) {
		return false
	}
	r.idx++
	return true
}

func (r *fakeCHRows) Scan(dest ...any) error {
	row := r.rows[r.idx-1]
	if len(dest) != len(row) {
		return fmt.Errorf("scan dest len %d != row len %d", len(dest), len(row))
	}
	for i := range dest {
		dv := reflect.ValueOf(dest[i])
		if dv.Kind() != reflect.Ptr {
			return fmt.Errorf("dest[%d] not pointer", i)
		}
		dv.Elem().Set(reflect.ValueOf(row[i]))
	}
	return nil
}

func (r *fakeCHRows) ScanStruct(any) error             { return errors.New("unused") }
func (r *fakeCHRows) ColumnTypes() []driver.ColumnType { return nil }
func (r *fakeCHRows) Totals(...any) error              { return nil }
func (r *fakeCHRows) Columns() []string                { return nil }
func (r *fakeCHRows) Close() error                     { return nil }
func (r *fakeCHRows) Err() error                       { return r.err }
func (r *fakeCHRows) HasData() bool                    { return len(r.rows) > 0 }

type fakeCHRow struct {
	vals []any
	err  error
}

func (r fakeCHRow) Err() error { return r.err }
func (r fakeCHRow) Scan(dest ...any) error {
	if r.err != nil {
		return r.err
	}
	for i := range dest {
		reflect.ValueOf(dest[i]).Elem().Set(reflect.ValueOf(r.vals[i]))
	}
	return nil
}
func (r fakeCHRow) ScanStruct(any) error { return r.err }

var _ column.Interface = (column.Interface)(nil)

type recordedQuery struct {
	sql  string
	args []any
}

type fakeAuditCHConn struct {
	mu      sync.Mutex
	queries []recordedQuery
	queryFn func(sql string, args []any) (driver.Rows, error)
	rowFn   func(sql string, args []any) driver.Row
}

func (c *fakeAuditCHConn) Query(_ context.Context, query string, args ...any) (driver.Rows, error) {
	c.mu.Lock()
	c.queries = append(c.queries, recordedQuery{sql: query, args: args})
	c.mu.Unlock()
	return c.queryFn(query, args)
}

func (c *fakeAuditCHConn) QueryRow(_ context.Context, query string, args ...any) driver.Row {
	c.mu.Lock()
	c.queries = append(c.queries, recordedQuery{sql: query, args: args})
	c.mu.Unlock()
	if c.rowFn != nil {
		return c.rowFn(query, args)
	}
	return fakeCHRow{err: errors.New("no rows")}
}

func TestFetchBlockLiability_SinglePassQueryAndPropagatesErrors(t *testing.T) {
	ctx := context.Background()
	runID := uuid.New()

	queries := 0
	conn := &fakeAuditCHConn{
		queryFn: func(q string, _ []any) (driver.Rows, error) {
			queries++
			if strings.Contains(q, "v_block_liability_monthly") {
				t.Fatalf("fetchBlockLiability must not redundantly query v_block_liability_monthly:\n%s", q)
			}
			if !strings.Contains(q, "FROM policy_monthly_period") || !strings.Contains(q, "sum(eom_account_value)") || !strings.Contains(q, "sum(maturity_benefit)") {
				t.Fatalf("unexpected query:\n%s", q)
			}
			return &fakeCHRows{rows: [][]any{
				{"block_1", uint32(1), 1000.0, 200.0, 50.0, 42.5, 9.8, 25000.0, 125.0},
			}}, nil
		},
	}

	rows, err := fetchBlockLiability(ctx, conn, runID)
	if err != nil {
		t.Fatalf("fetchBlockLiability: %v", err)
	}
	if queries != 1 {
		t.Fatalf("fetchBlockLiability issued %d queries, want 1", queries)
	}
	if len(rows) != 1 || rows[0].totalExpenses != 42.5 || rows[0].totalAccountValue != 25000.0 || rows[0].totalMaturityBenefits != 125.0 {
		t.Fatalf("unexpected rows: %+v", rows)
	}

	// Verify BuildAuditFromClickhouse propagates block liability query errors
	// instead of silently proceeding with zero liability aggregates.
	errConn := &fakeAuditCHConn{
		queryFn: func(q string, _ []any) (driver.Rows, error) {
			switch {
			case strings.Contains(q, "SELECT DISTINCT policy_id"):
				return &fakeCHRows{rows: [][]any{{"P001"}}}, nil
			case strings.Contains(q, "FROM block_asset_monthly"):
				return &fakeCHRows{}, nil
			case strings.Contains(q, "sum(eom_account_value)"):
				return nil, errors.New("clickhouse read timeout")
			default:
				return &fakeCHRows{}, nil
			}
		},
	}
	if _, err := buildAuditFromClickhouseConn(ctx, errConn, runID, t.TempDir(), AuditPageOptions{}); err == nil {
		t.Fatalf("expected buildAuditFromClickhouseConn to propagate fetchBlockLiability error, got nil")
	}
}

func TestBuildAuditFromClickhouseWithOptions_PaginatesPolicyQueries(t *testing.T) {
	ctx := context.Background()
	runID := uuid.New()

	allPolicies := make([][]any, 60)
	for i := range 60 {
		allPolicies[i] = []any{fmt.Sprintf("P%03d", i+1)}
	}

	var capturedPeriodSlice []string
	var capturedReserveSlice []string
	conn := &fakeAuditCHConn{
		queryFn: func(q string, args []any) (driver.Rows, error) {
			switch {
			case strings.Contains(q, "SELECT DISTINCT policy_id"):
				return &fakeCHRows{rows: allPolicies}, nil
			case strings.Contains(q, "FROM block_asset_monthly"):
				return &fakeCHRows{rows: [][]any{
					{"block_1", uint32(1), 10.0, 5.0, 0.0, 1000.0, 0.004, 100.0, 900.0, 910.0, 10.0},
				}}, nil
			case strings.Contains(q, "FROM policy_monthly_period") && strings.Contains(q, "policy_id IN"):
				pids := args[1].([]string)
				capturedPeriodSlice = append([]string(nil), pids...)
				periodRows := make([][]any, len(pids))
				for i, pid := range pids {
					periodRows[i] = []any{
						pid, "block_1", uint32(1),
						100.0, 1.0, 50.0, 5.0, 2.0, 1.0,
						10000.0, 0.0, 90.0, 0.0, 144.0, 0.99,
						0.001, 0.002, uint8(1), 0.0,
					}
				}
				return &fakeCHRows{rows: periodRows}, nil
			case strings.Contains(q, "FROM policy_reserve_breakdown") && strings.Contains(q, "policy_id IN"):
				capturedReserveSlice = append([]string(nil), args[1].([]string)...)
				return &fakeCHRows{}, nil
			case strings.Contains(q, "sum(eom_account_value)"):
				return &fakeCHRows{rows: [][]any{
					{"block_1", uint32(1), 3000.0, 0.0, 0.0, 120.0, 59.4, 8640.0, 0.0},
				}}, nil
			default:
				t.Fatalf("unexpected query: %s", q)
				return nil, nil
			}
		},
	}

	out, err := buildAuditFromClickhouseConn(ctx, conn, runID, t.TempDir(), AuditPageOptions{
		Page:     2,
		PageSize: 25,
	})
	if err != nil {
		t.Fatalf("buildAuditFromClickhouseConn: %v", err)
	}
	if out.AuditCount != 60 {
		t.Errorf("AuditCount = %d, want 60", out.AuditCount)
	}
	if out.Page != 2 || out.TotalPages != 3 {
		t.Errorf("Page/TotalPages = %d/%d, want 2/3", out.Page, out.TotalPages)
	}
	if len(out.Policies) != 25 || out.Policies[0].PolicyID != "P026" || out.Policies[24].PolicyID != "P050" {
		t.Fatalf("unexpected page 2 policies: len=%d first=%s last=%s",
			len(out.Policies), out.Policies[0].PolicyID, out.Policies[len(out.Policies)-1].PolicyID)
	}
	if len(capturedPeriodSlice) != 25 || len(capturedReserveSlice) != 25 {
		t.Fatalf("expected bounded 25-policy IN slice, got period=%d reserve=%d",
			len(capturedPeriodSlice), len(capturedReserveSlice))
	}
}

func TestBuildInputRefs_LowercaseKindsAndPopulatedCalcLiteralValues(t *testing.T) {
	strPtr := func(s string) *string { return &s }
	fPtr := func(f float64) *float64 { return &f }

	entry := &FormulaCatalogEntry{
		Field:           "coi_charge",
		Basis:           "Current",
		Phase:           "DeductCoi",
		FormulaTemplate: "{nar} * {coi_rate} / {scale}",
		StructuralInputs: []StructuralInputRef{
			{Name: "nar", SourceKind: "calc", SourceField: strPtr("net_amount_at_risk")},
			{Name: "coi_rate", SourceKind: "assumption", SourceGroup: strPtr("coi"), SourceKeyTemplate: strPtr("age_45")},
			{Name: "face", SourceKind: "inforce", SourceValueField: strPtr("face_amount")},
			{Name: "prior_av", SourceKind: "state", SourceValueField: strPtr("account_value")},
			{Name: "scale", SourceKind: "literal", SourceValue: fPtr(1000.0)},
			{Name: "tsy10", SourceKind: "scenario", ScenarioID: strPtr("scen_1"), SourceValueField: strPtr("ust_10y")},
		},
	}

	refs := buildInputRefs(entry, "POL-001", 7, nil)
	bundle := newBundleFromRecords([]CalculationRecord{
		{PolicyID: "POL-001", Month: 7, Field: "net_amount_at_risk", Value: 95000.0, Basis: "Current", Phase: "DeductCoi"},
		{PolicyID: "POL-001", Month: 7, Field: "coi_charge", Value: 19.0, Basis: "Current", Phase: "DeductCoi", Inputs: refs},
	})
	populateCalcInputValues(bundle)

	rec := bundle.Resolve(7, "coi_charge")
	if rec == nil || len(rec.Inputs) != 6 {
		t.Fatalf("expected resolved record with 6 inputs, got %+v", rec)
	}

	wantKinds := []string{"calc", "assumption", "inforce", "state", "literal", "scenario"}
	for i, want := range wantKinds {
		if rec.Inputs[i].Source.Kind != want {
			t.Errorf("input[%d] Kind = %q, want lowercase %q", i, rec.Inputs[i].Source.Kind, want)
		}
	}
	if rec.Inputs[0].Source.PolicyID != "POL-001" || rec.Inputs[0].Source.Month != 7 || rec.Inputs[0].Value != 95000.0 {
		t.Errorf("calc input = %+v, want PolicyID=POL-001 Month=7 Value=95000", rec.Inputs[0])
	}
	if rec.Inputs[2].Source.Field != "face_amount" {
		t.Errorf("inforce field = %q, want face_amount", rec.Inputs[2].Source.Field)
	}
	if rec.Inputs[3].Source.Field != "account_value" {
		t.Errorf("state field = %q, want account_value", rec.Inputs[3].Source.Field)
	}
	if rec.Inputs[4].Value != 1000.0 {
		t.Errorf("literal Value = %v, want 1000.0", rec.Inputs[4].Value)
	}
	if rec.Inputs[5].Source.ScenarioID != "scen_1" || rec.Inputs[5].Source.Field != "ust_10y" {
		t.Errorf("scenario source = %+v, want scen_1 / ust_10y", rec.Inputs[5].Source)
	}
}

func TestFormulaCatalog_DataDirSanitizationAndNonMissingMemoization(t *testing.T) {
	tmpData := t.TempDir()

	// 1. Traversal attempts must be rejected as CatalogStatusMissing.
	for _, bad := range []string{"../escape", "foo/bar", "..", ".", ""} {
		if _, status := LoadCatalogForVersionWithStatusInDir(tmpData, bad); status != CatalogStatusMissing {
			t.Errorf("LoadCatalogForVersionWithStatusInDir(%q) = %v, want Missing", bad, status)
		}
	}

	// 2. Missing status must NOT be memoized: writing catalog.toml later succeeds.
	ver := "deadbeef12345678"
	if _, status := LoadCatalogForVersionWithStatusInDir(tmpData, ver); status != CatalogStatusMissing {
		t.Fatalf("expected Missing before file exists, got %v", status)
	}

	catDir := filepath.Join(tmpData, "calculation_formulas", ver)
	if err := os.MkdirAll(catDir, 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	catFile := filepath.Join(catDir, "catalog.toml")
	content := `
[[entry]]
field = "coi_charge"
basis = "Current"
phase = "DeductCoi"
formula_template = "coi = nar * rate"
note_template = ""
`
	if err := os.WriteFile(catFile, []byte(content), 0o644); err != nil {
		t.Fatalf("write catalog.toml: %v", err)
	}

	cat, status := LoadCatalogForVersionWithStatusInDir(tmpData, ver)
	if status != CatalogStatusAvailable || cat.Find("coi_charge", "Current", "DeductCoi") == nil {
		t.Fatalf("expected Available after writing catalog.toml, got status=%v entries=%d", status, len(cat.Entries))
	}

	// 3. Available status IS memoized: deleting the file still serves from cache.
	if err := os.Remove(catFile); err != nil {
		t.Fatalf("remove catalog.toml: %v", err)
	}
	catCached, statusCached := LoadCatalogForVersionWithStatusInDir(tmpData, ver)
	if statusCached != CatalogStatusAvailable || catCached.Find("coi_charge", "Current", "DeductCoi") == nil {
		t.Fatalf("expected memoized Available catalog after file removal, got status=%v", statusCached)
	}
}

func TestFetchPolicyTraceRecords_AbsorbsUnknownTableAndPropagatesRealError(t *testing.T) {
	ctx := context.Background()
	runID := uuid.New()

	missingConn := &fakeAuditCHConn{
		queryFn: func(_ string, _ []any) (driver.Rows, error) {
			return nil, errors.New("Code: 60 (UNKNOWN_TABLE): policy_calculation_trace doesn't exist")
		},
	}
	recs, err := fetchPolicyTraceRecords(ctx, missingConn, runID, "P1", "", nil, CatalogStatusMissing, nil)
	if err != nil {
		t.Fatalf("UNKNOWN_TABLE should degrade to (nil, nil), got err=%v", err)
	}
	if recs != nil {
		t.Fatalf("UNKNOWN_TABLE should return nil records, got %+v", recs)
	}

	netErrConn := &fakeAuditCHConn{
		queryFn: func(_ string, _ []any) (driver.Rows, error) {
			return nil, errors.New("dial tcp 192.0.2.10:9000: connection refused")
		},
	}
	if _, err := fetchPolicyTraceRecords(ctx, netErrConn, runID, "P1", "", nil, CatalogStatusMissing, nil); err == nil {
		t.Fatalf("expected real ClickHouse connection error to propagate, got nil")
	}
}
