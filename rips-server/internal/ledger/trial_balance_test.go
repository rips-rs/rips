package ledger

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"
	"github.com/shopspring/decimal"
)

type fakeLedgerRows struct {
	rows [][]any
	idx  int
}

func (r *fakeLedgerRows) Next() bool {
	if r.idx >= len(r.rows) {
		return false
	}
	r.idx++
	return true
}

func (r *fakeLedgerRows) Scan(dest ...any) error {
	row := r.rows[r.idx-1]
	if len(dest) != len(row) {
		return fmt.Errorf("dest len %d != row len %d", len(dest), len(row))
	}
	for i := range dest {
		reflect.ValueOf(dest[i]).Elem().Set(reflect.ValueOf(row[i]))
	}
	return nil
}

func (r *fakeLedgerRows) ScanStruct(any) error             { return nil }
func (r *fakeLedgerRows) ColumnTypes() []driver.ColumnType { return nil }
func (r *fakeLedgerRows) Totals(...any) error              { return nil }
func (r *fakeLedgerRows) Columns() []string                { return nil }
func (r *fakeLedgerRows) Close() error                     { return nil }
func (r *fakeLedgerRows) Err() error                       { return nil }
func (r *fakeLedgerRows) HasData() bool                    { return len(r.rows) > 0 }

type fakeLedgerConn struct {
	queries []string
	fn      func(query string, args []any) (driver.Rows, error)
}

func (c *fakeLedgerConn) Query(_ context.Context, query string, args ...any) (driver.Rows, error) {
	c.queries = append(c.queries, query)
	return c.fn(query, args)
}

func TestTrialBalanceQueries_UsePreAggregatedMVAndPreserveEntryCountSubAccountMonth(t *testing.T) {
	ctx := context.Background()
	runID := uuid.New()
	d100 := decimal.NewFromInt(100)
	d40 := decimal.NewFromInt(40)

	conn := &fakeLedgerConn{
		fn: func(q string, _ []any) (driver.Rows, error) {
			if !strings.Contains(q, "FROM v_run_subaccount_monthly") {
				t.Fatalf("expected query against v_run_subaccount_monthly, got:\n%s", q)
			}
			switch {
			case strings.Contains(q, "GROUP BY account_code, account_type"):
				return &fakeLedgerRows{rows: [][]any{
					{"00110100", "Asset", uint64(374), d100, d40},
				}}, nil
			case strings.Contains(q, "GROUP BY sub_account"):
				return &fakeLedgerRows{rows: [][]any{
					{"", uint64(2), decimal.NewFromInt(10), decimal.Zero},
					{"coi_charge", uint64(372), decimal.NewFromInt(90), d40},
				}}, nil
			case strings.Contains(q, "GROUP BY projection_month"):
				return &fakeLedgerRows{rows: [][]any{
					{uint32(1), d100, d40},
				}}, nil
			default:
				t.Fatalf("unexpected query shape:\n%s", q)
				return nil, nil
			}
		},
	}

	tb, err := fetchTrialBalanceConn(ctx, conn, runID)
	if err != nil {
		t.Fatalf("fetchTrialBalanceConn: %v", err)
	}
	if len(tb) != 1 || tb[0].Entries != 374 || !tb[0].Net().Equal(decimal.NewFromInt(60)) {
		t.Fatalf("unexpected trial balance: %+v", tb)
	}

	subs, err := fetchAccountSubAccountsConn(ctx, conn, runID, "00110100")
	if err != nil {
		t.Fatalf("fetchAccountSubAccountsConn: %v", err)
	}
	if len(subs) != 2 || subs[1].SubAccount != "coi_charge" || subs[1].Entries != 372 {
		t.Fatalf("unexpected sub-account rows: %+v", subs)
	}

	months, err := fetchAccountMonthlyConn(ctx, conn, runID, "00110100")
	if err != nil {
		t.Fatalf("fetchAccountMonthlyConn: %v", err)
	}
	if len(months) != 1 || months[0].Month != 1 || !months[0].Debit.Equal(d100) {
		t.Fatalf("unexpected monthly rows: %+v", months)
	}

	// Verify fallback to projection_transactions ONLY on Code: 60 (UNKNOWN_TABLE),
	// while non-schema query errors propagate directly.
	fallbackConn := &fakeLedgerConn{
		fn: func(q string, _ []any) (driver.Rows, error) {
			if strings.Contains(q, "FROM v_run_subaccount_monthly") {
				return nil, errors.New("Code: 60 (UNKNOWN_TABLE): v_run_subaccount_monthly doesn't exist")
			}
			return &fakeLedgerRows{rows: [][]any{
				{"00110100", "Asset", uint64(12), d100, d40},
			}}, nil
		},
	}
	tbFallback, err := fetchTrialBalanceConn(ctx, fallbackConn, runID)
	if err != nil || len(tbFallback) != 1 || tbFallback[0].Entries != 12 {
		t.Fatalf("expected UNKNOWN_TABLE fallback to succeed, got rows=%+v err=%v", tbFallback, err)
	}

	realErrConn := &fakeLedgerConn{
		fn: func(_ string, _ []any) (driver.Rows, error) {
			return nil, errors.New("dial tcp timeout")
		},
	}
	if _, err := fetchTrialBalanceConn(ctx, realErrConn, runID); err == nil {
		t.Fatal("expected non-schema ClickHouse error to propagate")
	}
}

func TestClickhouseMigration37_SchemaInvariants(t *testing.T) {
	migPath := filepath.Join("..", "..", "..", "migrations", "clickhouse", "37_ttl_and_subaccount_monthly.sql")
	raw, err := os.ReadFile(migPath)
	if err != nil {
		t.Fatalf("read migration 37: %v", err)
	}
	sql := string(raw)

	for _, mustContain := range []string{
		"ALTER TABLE direction_changes",
		"ALTER TABLE projection_runs_metadata",
		"MODIFY SETTING ttl_only_drop_parts = 0",
		"MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE",
		"CREATE MATERIALIZED VIEW IF NOT EXISTS v_run_subaccount_monthly",
		"PARTITION BY projection_run_id",
		"ORDER BY (projection_run_id, account_code, account_type, sub_account, projection_month)",
		"count()     AS entry_count",
	} {
		if !strings.Contains(sql, mustContain) {
			t.Errorf("migration 37 missing required clause %q", mustContain)
		}
	}
	// Verify v_run_account_monthly is untouched (REQ-206 / REQ-504).
	if strings.Contains(sql, "DROP VIEW") && strings.Contains(sql, "v_run_account_monthly") {
		t.Error("migration 37 must not alter v_run_account_monthly")
	}
}

func TestClickhouseMigrations_HygieneInvariants(t *testing.T) {
	migDir := filepath.Join("..", "..", "..", "migrations", "clickhouse")
	entries, err := os.ReadDir(migDir)
	if err != nil {
		t.Fatalf("read %s: %v", migDir, err)
	}

	sqlCount := 0
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".sql") {
			continue
		}
		sqlCount++
		raw, err := os.ReadFile(filepath.Join(migDir, e.Name()))
		if err != nil {
			t.Fatalf("read %s: %v", e.Name(), err)
		}
		for i, line := range strings.Split(string(raw), "\n") {
			trimmed := strings.TrimSpace(line)
			if trimmed == "" || strings.HasPrefix(trimmed, "--") {
				continue
			}
			upper := strings.ToUpper(trimmed)
			if strings.HasPrefix(upper, "USE ") {
				t.Errorf("%s:%d hardcodes USE statement: %s", e.Name(), i+1, trimmed)
			}
			if strings.HasPrefix(upper, "CREATE DATABASE") {
				t.Errorf("%s:%d hardcodes CREATE DATABASE: %s", e.Name(), i+1, trimmed)
			}
			if strings.Contains(strings.ToLower(trimmed), "projections.") {
				t.Errorf("%s:%d hardcodes projections. qualifier: %s", e.Name(), i+1, trimmed)
			}
			if strings.Contains(upper, "ADD INDEX ") && !strings.Contains(upper, "ADD INDEX IF NOT EXISTS") {
				t.Errorf("%s:%d missing IF NOT EXISTS on ADD INDEX: %s", e.Name(), i+1, trimmed)
			}
		}
	}
	if sqlCount < 40 {
		t.Fatalf("expected >= 40 ClickHouse SQL migrations, found %d", sqlCount)
	}

	// Verify fresh-deployment TTLs on MVs and projection_results_summary.
	for _, tc := range []struct {
		file string
		must []string
	}{
		{
			file: "01_initial_schema.sql",
			must: []string{"TTL insert_time + INTERVAL 3 MONTH DELETE", "ADD INDEX IF NOT EXISTS idx_policy_number", "ADD INDEX IF NOT EXISTS idx_account_code"},
		},
		{
			file: "09_v_block_liability_monthly.sql",
			must: []string{"TTL insert_time + INTERVAL 3 MONTH DELETE", "ttl_only_drop_parts = 1", "AS insert_time"},
		},
		{
			file: "10_v_run_account_monthly.sql",
			must: []string{"TTL insert_time + INTERVAL 3 MONTH DELETE", "ttl_only_drop_parts = 1", "AS insert_time"},
		},
		{
			file: "22_v_block_liability_policy_charges.sql",
			must: []string{"TTL insert_time + INTERVAL 3 MONTH DELETE", "ttl_only_drop_parts = 1", "AS insert_time"},
		},
	} {
		raw, err := os.ReadFile(filepath.Join(migDir, tc.file))
		if err != nil {
			t.Fatalf("read %s: %v", tc.file, err)
		}
		sql := string(raw)
		for _, clause := range tc.must {
			if !strings.Contains(sql, clause) {
				t.Errorf("%s missing required clause %q", tc.file, clause)
			}
		}
	}

	// Verify run_migrations.sh excludes manual .sh operator scripts.
	runnerRaw, err := os.ReadFile(filepath.Join(migDir, "run_migrations.sh"))
	if err != nil {
		t.Fatalf("read run_migrations.sh: %v", err)
	}
	if strings.Contains(string(runnerRaw), "[0-9][0-9]_*.sh") {
		t.Error("run_migrations.sh must not auto-glob numbered .sh scripts")
	}
}
