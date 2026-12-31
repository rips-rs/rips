//go:build integration

package auditworkbook

// Integration tests for the T-011/T-012 readers against a live ClickHouse
// holding a golden-audit run (GOLDEN.md). Run with:
//
//	cd rips-server && go test -tags=integration ./internal/auditworkbook/ -v
//
// The golden run is discovered by signature (policy "1", 240 months, zero
// month-1 BOM AV and a $300 month-1 premium — the corrected new-business
// opening, fix/premium-issue-collection), or pinned explicitly via
// AW_GOLDEN_RUN_ID. Skips when ClickHouse or a golden run is unavailable,
// matching the repo's integration-test convention.

import (
	"context"
	"fmt"
	"math"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
	"github.com/joho/godotenv"
)

const goldenPolicyID = "1"

func testConn(t *testing.T) clickhouse.Conn {
	t.Helper()
	root, err := filepath.Abs("../../..")
	if err != nil {
		t.Fatal(err)
	}
	_ = godotenv.Load(filepath.Join(root, ".env"))

	chURL := os.Getenv("CLICKHOUSE_URL")
	chDB := os.Getenv("CLICKHOUSE_DATABASE")
	if chURL == "" {
		t.Skip("CLICKHOUSE_URL not set — skipping ClickHouse integration test")
	}
	if chDB == "" {
		chDB = "projections"
	}
	opts, err := clickhouse.ParseDSN(chURL + "/" + chDB +
		"?username=" + url.QueryEscape(os.Getenv("CLICKHOUSE_USERNAME")) +
		"&password=" + url.QueryEscape(os.Getenv("CLICKHOUSE_PASSWORD")) + "&dial_timeout=5s")
	if err != nil {
		t.Skipf("parse clickhouse DSN: %v", err)
	}
	conn, err := clickhouse.Open(opts)
	if err != nil {
		t.Skipf("open clickhouse: %v", err)
	}
	if err := conn.Ping(context.Background()); err != nil {
		t.Skipf("ping clickhouse: %v", err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	return conn
}

func goldenRunID(t *testing.T, conn clickhouse.Conn) uuid.UUID {
	t.Helper()
	if pinned := os.Getenv("AW_GOLDEN_RUN_ID"); pinned != "" {
		rid, err := uuid.Parse(pinned)
		if err != nil {
			t.Fatalf("AW_GOLDEN_RUN_ID %q: %v", pinned, err)
		}
		return rid
	}
	var runIDStr string
	err := conn.QueryRow(context.Background(), fmt.Sprintf(`
		SELECT toString(run_id)
		FROM policy_monthly_period
		WHERE policy_id = '%s'
		GROUP BY run_id
		HAVING count() = 240
		   AND minIf(bom_account_value, month = 1) = 0
		   AND minIf(premium, month = 1) = 300
		   AND (startsWith(any(block_id), 'ul_standard_') OR startsWith(any(block_id), 'ul_reserve_demo_'))
		ORDER BY max(insert_time) DESC
		LIMIT 1
	`, goldenPolicyID)).Scan(&runIDStr)
	// The block filter keeps the audit golden's mechanics (ul_standard and
	// its ul_reserve_demo clone): the xxx-axxx ULSG golden shares the
	// 240-month / 300-premium shape but carries different loads (month-1
	// expenses 143 vs 222.5) and was being picked as the "latest golden".
	if err != nil || runIDStr == "" {
		t.Skip("no golden-audit run found in ClickHouse — run the GOLDEN.md command first")
	}
	rid, err := uuid.Parse(runIDStr)
	if err != nil {
		t.Skipf("parse run_id %q: %v", runIDStr, err)
	}
	return rid
}

// T-011 verify: exactly N_months rows; BOM AV month 1 equals the known
// initial AV; EOM AV month 12 matches the hand-verified value (GOLDEN.md
// month walk, cross-checked live on run f79074cc).
func TestReadMonthlyPeriodsGolden(t *testing.T) {
	conn := testConn(t)
	runID := goldenRunID(t, conn)

	periods, err := ReadMonthlyPeriods(context.Background(), conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadMonthlyPeriods: %v", err)
	}
	if len(periods) != 240 {
		t.Fatalf("got %d period rows, want 240", len(periods))
	}
	for i, p := range periods {
		if p.Month != uint32(i+1) {
			t.Fatalf("row %d has month %d, want %d (1-based, contiguous)", i, p.Month, i+1)
		}
	}
	if got := periods[0].BomAccountValue; math.Abs(got) > 1e-9 {
		t.Errorf("BOM AV month 1 = %v, want 0 (new business opens at zero AV)", got)
	}
	if got := periods[11].EomAccountValue; math.Abs(got-2205.4193) > 1e-3 {
		t.Errorf("EOM AV month 12 = %v, want 2205.4193", got)
	}
}

// T-012 verify: NAR present for all months when trace data exists; the
// zero-rows error names the capture prerequisite.
func TestReadTraceNARGolden(t *testing.T) {
	conn := testConn(t)
	runID := goldenRunID(t, conn)
	ctx := context.Background()

	nar, err := ReadTraceNAR(ctx, conn, runID, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadTraceNAR: %v", err)
	}
	if len(nar) != 240 {
		t.Fatalf("got NAR for %d months, want 240", len(nar))
	}
	// Month-1 NAR = 250000×(1.04)^(-1/12) − 77.50 (GOLDEN.md walk).
	if got := nar[1]; math.Abs(got-249106.7357) > 1e-3 {
		t.Errorf("NAR month 1 = %v, want 249106.7357", got)
	}

	_, err = ReadTraceNAR(ctx, conn, uuid.Nil, goldenPolicyID)
	if err == nil {
		t.Fatal("ReadTraceNAR on an absent run: want a named error, got nil")
	}
	if want := "capture_calculation_trace"; !strings.Contains(err.Error(), want) {
		t.Errorf("error %q does not mention %q", err, want)
	}
}

// T-131 verify: the solved-premium reader returns the golden value on the
// solve run, and a NAMED error against a run that never used the strategy
// (the audit golden).
func TestReadSolvedEndowmentPremium(t *testing.T) {
	conn := testConn(t)
	ctx := context.Background()

	solveRun := solveGoldenRunID(t, conn)
	solved, err := ReadSolvedEndowmentPremium(ctx, conn, solveRun, goldenPolicyID)
	if err != nil {
		t.Fatalf("ReadSolvedEndowmentPremium: %v", err)
	}
	if math.Abs(solved-3728.33) > 1e-9 {
		t.Errorf("solved premium = %v, want the pinned golden 3728.33 (GOLDEN.md)", solved)
	}

	auditRun := goldenRunID(t, conn) // non-solve run
	_, err = ReadSolvedEndowmentPremium(ctx, conn, auditRun, goldenPolicyID)
	if err == nil {
		t.Fatal("ReadSolvedEndowmentPremium on a non-solve run: want a named error, got nil")
	}
	if !strings.Contains(err.Error(), "solved_endowment_premium") || !strings.Contains(err.Error(), "solve_to_maturity") {
		t.Errorf("error %q does not name the missing record and the strategy prerequisite", err)
	}
}
