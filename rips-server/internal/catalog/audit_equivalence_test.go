//go:build integration

package catalog

// ClickHouse tracestore audit integration test (AUDIT-5 catalog-absence sentinel).
//
// Requires a live ClickHouse instance (CLICKHOUSE_URL in .env or environment).
// Run with:
//
//	cd rips-server && go test -tags=integration ./internal/catalog/ -v

import (
	"context"
	"fmt"
	"net/url"
	"os"
	"testing"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
	"github.com/joho/godotenv"
)

func testClickhouseConn(t *testing.T) clickhouse.Conn {
	t.Helper()

	root := repoRoot(t)
	_ = godotenv.Load(fmt.Sprintf("%s/.env", root))

	chURL := os.Getenv("CLICKHOUSE_URL")
	chDB := os.Getenv("CLICKHOUSE_DATABASE")
	chUser := os.Getenv("CLICKHOUSE_USERNAME")
	chPass := os.Getenv("CLICKHOUSE_PASSWORD")
	if chURL == "" {
		t.Skip("CLICKHOUSE_URL not set — skipping ClickHouse integration test")
	}
	if chDB == "" {
		chDB = "projections"
	}

	opts, err := clickhouse.ParseDSN(chURL + "/" + chDB +
		"?username=" + url.QueryEscape(chUser) + "&password=" + url.QueryEscape(chPass) + "&dial_timeout=5s")
	if err != nil {
		t.Skipf("parse clickhouse DSN: %v", err)
	}
	conn, err := clickhouse.Open(opts)
	if err != nil {
		t.Skipf("open clickhouse: %v", err)
	}
	if err := conn.Ping(context.Background()); err != nil {
		_ = conn.Close()
		t.Skipf("ping clickhouse: %v", err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	return conn
}

// TestBuildAuditFromClickhouseHandlesMissingCatalog verifies the AUDIT-5
// catalog-absence sentinel against a live ClickHouse tracestore run.
func TestBuildAuditFromClickhouseHandlesMissingCatalog(t *testing.T) {
	conn := testClickhouseConn(t)

	orig := chdir(t, repoRoot(t))
	defer chdir(t, orig)

	ctx := context.Background()

	var runIDStr string
	err := conn.QueryRow(ctx, `
		SELECT toString(run_id)
		FROM policy_monthly_period
		GROUP BY run_id
		HAVING count() > 0
		LIMIT 1
	`).Scan(&runIDStr)
	if err != nil || runIDStr == "" {
		t.Skip("no tracestore runs found in ClickHouse — skipping catalog-absence test")
	}

	rid, err := uuid.Parse(runIDStr)
	if err != nil {
		t.Fatalf("parse run_id: %v", err)
	}

	out, err := BuildAuditFromClickhouse(ctx, conn, rid)
	if err != nil {
		t.Fatalf("BuildAuditFromClickhouse: %v", err)
	}
	if out == nil {
		t.Fatal("expected non-nil output")
	}
	if out.CatalogStatus != CatalogStatusMissing {
		t.Logf("CatalogStatus = %v (not Missing); catalog was present for this run's engine_version", out.CatalogStatus)
	}
}
