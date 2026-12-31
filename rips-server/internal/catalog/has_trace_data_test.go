package catalog

// T-2.1: stub-based unit tests for HasTraceData.
//
// These tests use a minimal stub clickhouse.Conn that satisfies the interface
// using the same functional-adapter pattern as audit_routing_test.go. No live
// ClickHouse connection is required.
//
// HasTraceData does not exist yet — these tests will fail to compile until
// T-2.3 implements the function. That is intentional TDD ordering.
//
// Satisfies: REQ-042, REQ-016.

import (
	"context"
	"errors"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2/lib/column"
	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/ClickHouse/clickhouse-go/v2/lib/proto"
	"github.com/google/uuid"
)

// ── Minimal stub clickhouse.Conn ─────────────────────────────────────────────
//
// clickhouse.Conn is driver.Conn, an 8-method interface. We implement every
// method; only QueryRow matters for HasTraceData — the others panic if called
// unexpectedly, which makes test failures immediately obvious.

// stubRow is a minimal driver.Row that either returns a value or an error.
type stubRow struct {
	scanValue *int // nil means no rows (simulate empty result set)
	err       error
}

func (r *stubRow) Err() error { return r.err }
func (r *stubRow) Scan(dest ...any) error {
	if r.err != nil {
		return r.err
	}
	if r.scanValue == nil {
		// Simulate "no rows": return the driver's sql.ErrNoRows analogue.
		// The clickhouse driver uses io.EOF internally for the no-rows case
		// but surfaces it as an error on Scan. We return a simple sentinel
		// that HasTraceData treats as "false, nil" per REQ-016.
		return errors.New("sql: no rows in result set")
	}
	if len(dest) > 0 {
		if p, ok := dest[0].(*int); ok {
			*p = *r.scanValue
		}
	}
	return nil
}
func (r *stubRow) ScanStruct(any) error { panic("stubRow.ScanStruct not implemented") }

// stubRows is a minimal driver.Rows used by stubs that need to return from Query.
type stubRows struct{}

func (r *stubRows) Next() bool                       { return false }
func (r *stubRows) Scan(...any) error                { return nil }
func (r *stubRows) ScanStruct(any) error             { return nil }
func (r *stubRows) ColumnTypes() []driver.ColumnType { return nil }
func (r *stubRows) Totals(...any) error              { return nil }
func (r *stubRows) Columns() []string                { return nil }
func (r *stubRows) Close() error                     { return nil }
func (r *stubRows) Err() error                       { return nil }
func (r *stubRows) HasData() bool                    { return false }

// stubConn satisfies driver.Conn with a configurable QueryRow response.
// Only QueryRow is meaningful for HasTraceData; other methods panic on use.
type stubConn struct {
	driver.Conn // satisfies unimplemented minor-version additions (QueryFormat, InsertFormat)
	queryRowFn  func(ctx context.Context, query string, args ...any) driver.Row
	queryFn     func(ctx context.Context, query string, args ...any) (driver.Rows, error)
}

func (s *stubConn) Contributors() []string { return nil }
func (s *stubConn) ServerVersion() (*proto.ServerHandshake, error) {
	return nil, errors.New("stub: ServerVersion not implemented")
}
func (s *stubConn) Select(_ context.Context, _ any, _ string, _ ...any) error {
	panic("stubConn.Select not called in HasTraceData tests")
}
func (s *stubConn) Query(ctx context.Context, query string, args ...any) (driver.Rows, error) {
	if s.queryFn != nil {
		return s.queryFn(ctx, query, args...)
	}
	panic("stubConn.Query not expected in HasTraceData tests")
}
func (s *stubConn) QueryRow(ctx context.Context, query string, args ...any) driver.Row {
	if s.queryRowFn != nil {
		return s.queryRowFn(ctx, query, args...)
	}
	panic("stubConn.QueryRow called without queryRowFn set")
}
func (s *stubConn) PrepareBatch(_ context.Context, _ string, _ ...driver.PrepareBatchOption) (driver.Batch, error) {
	panic("stubConn.PrepareBatch not called in HasTraceData tests")
}
func (s *stubConn) Exec(_ context.Context, _ string, _ ...any) error {
	panic("stubConn.Exec not called in HasTraceData tests")
}
func (s *stubConn) AsyncInsert(_ context.Context, _ string, _ bool, _ ...any) error {
	panic("stubConn.AsyncInsert not called in HasTraceData tests")
}
func (s *stubConn) Ping(context.Context) error { return nil }
func (s *stubConn) Stats() driver.Stats        { return driver.Stats{} }
func (s *stubConn) Close() error               { return nil }

// Compile-time interface check.
var _ driver.Conn = (*stubConn)(nil)

// unused import guard for column package (pulled in by the Conn interface's
// Batch.Columns() return type). The reflect and time packages are used by
// the stub type assertions required to satisfy the driver.ColumnType interface
// returned by Rows.ColumnTypes(). We reference them here to silence the compiler.
var _ = reflect.TypeOf
var _ = time.Second
var _ = column.Interface(nil)

// ── Tests ─────────────────────────────────────────────────────────────────────

// TestHasTraceData_NonZeroCountReturnsTrue verifies that when policy_monthly_period
// has at least one row for the run, HasTraceData returns (true, nil).
//
// REQ-042 case 1: stub conn returns one row with value 1.
func TestHasTraceData_NonZeroCountReturnsTrue(t *testing.T) {
	runID := uuid.MustParse("00000000-0000-0000-0000-000000000001")
	one := 1
	conn := &stubConn{
		queryRowFn: func(_ context.Context, _ string, _ ...any) driver.Row {
			return &stubRow{scanValue: &one}
		},
	}

	has, err := HasTraceData(context.Background(), conn, runID)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if !has {
		t.Error("expected has=true when a row is returned, got false")
	}
}

// TestHasTraceData_ZeroRowsReturnsFalse verifies that when policy_monthly_period
// has no rows for the run, HasTraceData returns (false, nil).
//
// REQ-042 case 2: stub conn returns no rows (Scan returns an error indicating
// empty result set, which HasTraceData absorbs per REQ-016).
func TestHasTraceData_ZeroRowsReturnsFalse(t *testing.T) {
	runID := uuid.MustParse("00000000-0000-0000-0000-000000000002")
	conn := &stubConn{
		queryRowFn: func(_ context.Context, _ string, _ ...any) driver.Row {
			// scanValue == nil → Scan returns "no rows" error
			return &stubRow{scanValue: nil}
		},
	}

	has, err := HasTraceData(context.Background(), conn, runID)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if has {
		t.Error("expected has=false when no rows are returned, got true")
	}
}

// TestHasTraceData_ErrorReturnsFalseAndNoError verifies REQ-016 (non-fatal):
// when the stub returns a connection error, HasTraceData absorbs it and
// returns (false, nil) rather than propagating the error.
//
// REQ-042 case 3: error is absorbed, not propagated.
func TestHasTraceData_ErrorReturnsFalseAndNoError(t *testing.T) {
	runID := uuid.MustParse("00000000-0000-0000-0000-000000000003")
	connErr := errors.New("connection refused")
	conn := &stubConn{
		queryRowFn: func(_ context.Context, _ string, _ ...any) driver.Row {
			return &stubRow{err: connErr}
		},
	}

	has, err := HasTraceData(context.Background(), conn, runID)
	if err != nil {
		t.Fatalf("expected nil error (REQ-016 non-fatal), got: %v", err)
	}
	if has {
		t.Error("expected has=false when conn errors, got true")
	}
}

type oneRowStubRows struct {
	stubRows
	used bool
}

func (r *oneRowStubRows) Next() bool {
	if r.used {
		return false
	}
	r.used = true
	return true
}

func TestLoadPolicyTraceMonths_ExistingPolicyEmptyMonthReturnsEmptyBundle(t *testing.T) {
	runID := uuid.MustParse("00000000-0000-0000-0000-000000000010")
	var existenceQueries atomic.Int32
	conn := &stubConn{
		queryFn: func(_ context.Context, query string, _ ...any) (driver.Rows, error) {
			if strings.Contains(query, "SELECT 1") && strings.Contains(query, "policy_monthly_period") {
				existenceQueries.Add(1)
				return &oneRowStubRows{}, nil
			}
			return &stubRows{}, nil
		},
	}

	bundle, err := LoadPolicyTraceMonthsFromClickhouseInDir(
		context.Background(), conn, runID, "P001", "", "", []uint32{999},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if bundle == nil {
		t.Fatal("expected non-nil empty TraceBundle for existing policy queried at empty month, got nil")
	}
	if bundle.PolicyID != "P001" {
		t.Errorf("PolicyID = %q, want P001", bundle.PolicyID)
	}
	if len(bundle.Records) != 0 {
		t.Errorf("Records len = %d, want 0", len(bundle.Records))
	}
	if existenceQueries.Load() != 1 {
		t.Errorf("expected 1 existence query, got %d", existenceQueries.Load())
	}
}

func TestLoadPolicyTraceMonths_MissingPolicyReturnsNil(t *testing.T) {
	runID := uuid.MustParse("00000000-0000-0000-0000-000000000011")
	var existenceQueries atomic.Int32
	conn := &stubConn{
		queryFn: func(_ context.Context, query string, _ ...any) (driver.Rows, error) {
			if strings.Contains(query, "SELECT 1") && strings.Contains(query, "policy_monthly_period") {
				existenceQueries.Add(1)
			}
			return &stubRows{}, nil
		},
	}

	bundle, err := LoadPolicyTraceMonthsFromClickhouseInDir(
		context.Background(), conn, runID, "MISSING", "", "", []uint32{1},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if bundle != nil {
		t.Fatalf("expected nil bundle for nonexistent policy, got %+v", bundle)
	}
	if existenceQueries.Load() != 1 {
		t.Errorf("expected 1 existence query, got %d", existenceQueries.Load())
	}
}

func TestLoadPolicyTraceUnfiltered_MissingPolicySkipsExistenceQuery(t *testing.T) {
	runID := uuid.MustParse("00000000-0000-0000-0000-000000000012")
	var existenceQueries atomic.Int32
	conn := &stubConn{
		queryFn: func(_ context.Context, query string, _ ...any) (driver.Rows, error) {
			if strings.Contains(query, "SELECT 1") {
				existenceQueries.Add(1)
			}
			return &stubRows{}, nil
		},
	}

	bundle, err := LoadPolicyTraceFromClickhouseInDir(
		context.Background(), conn, runID, "MISSING", "", "",
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if bundle != nil {
		t.Fatalf("expected nil bundle, got %+v", bundle)
	}
	if existenceQueries.Load() != 0 {
		t.Errorf("unfiltered load must not run redundant existence query, got %d", existenceQueries.Load())
	}
}
