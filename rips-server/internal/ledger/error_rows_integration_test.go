//go:build integration

package ledger

import (
	"context"
	"fmt"
	"os"
	"testing"
	"time"

	"github.com/google/uuid"
)

// newTestCHClient constructs a CHClient from CLICKHOUSE_URL / CLICKHOUSE_DATABASE
// environment variables. Tests skip when CLICKHOUSE_URL is not set.
func newTestCHClient(t *testing.T) *CHClient {
	t.Helper()
	url := os.Getenv("CLICKHOUSE_URL")
	if url == "" {
		t.Skip("CLICKHOUSE_URL not set; skipping integration test")
	}
	cfg := CHConfig{
		URL:      url,
		Database: coalesce(os.Getenv("CLICKHOUSE_DATABASE"), "projections"),
		Username: coalesce(os.Getenv("CLICKHOUSE_USERNAME"), "default"),
		Password: os.Getenv("CLICKHOUSE_PASSWORD"),
	}
	ch, err := NewCHClient(cfg)
	if err != nil {
		t.Fatalf("NewCHClient: %v", err)
	}
	t.Cleanup(func() { _ = ch.Close() })
	return ch
}

func coalesce(a, b string) string {
	if a != "" {
		return a
	}
	return b
}

// TestInsertRunErrors_WritesAndReadsBack inserts a synthetic RunErrorRow
// with all non-default fields populated, reads it back by run_id, and
// asserts the values match. Deletes the test row afterwards.
func TestInsertRunErrors_WritesAndReadsBack(t *testing.T) {
	ch := newTestCHClient(t)
	ctx := context.Background()

	runID := uuid.New()
	jobID := uuid.New()
	now := time.Now().UTC().Truncate(time.Millisecond)

	row := RunErrorRow{
		RunID:         runID,
		JobID:         jobID,
		OccurredAt:    now,
		Source:        RunErrSrcEnginePanic,
		Phase:         RunErrPhasePostRun,
		Severity:      SeverityCritical,
		Message:       "integration test panic message",
		Details:       `{"test":true}`,
		EngineVersion: "test-0.0.0",
		WorkerID:      "test-worker-1",
	}

	if err := ch.InsertRunErrors(ctx, []RunErrorRow{row}); err != nil {
		t.Fatalf("InsertRunErrors: %v", err)
	}

	// Read back using FetchRunErrors with run_id filter.
	got, err := ch.FetchRunErrors(ctx, RunErrorFilter{RunID: runID})
	if err != nil {
		t.Fatalf("FetchRunErrors: %v", err)
	}
	if len(got) == 0 {
		t.Fatal("FetchRunErrors returned no rows after insert")
	}

	r := got[0]
	assertEq(t, "RunID", r.RunID, runID)
	assertEq(t, "JobID", r.JobID, jobID)
	assertEq(t, "Source", r.Source, RunErrSrcEnginePanic)
	assertEq(t, "Phase", r.Phase, RunErrPhasePostRun)
	assertEq(t, "Severity", r.Severity, SeverityCritical)
	assertEq(t, "Message", r.Message, "integration test panic message")
	assertEq(t, "Details", r.Details, `{"test":true}`)
	assertEq(t, "EngineVersion", r.EngineVersion, "test-0.0.0")
	assertEq(t, "WorkerID", r.WorkerID, "test-worker-1")

	// Cleanup: ClickHouse lightweight deletes are async, but ALTER TABLE
	// DELETE is the prescribed cleanup pattern for integration tests.
	if err := ch.conn.Exec(ctx,
		fmt.Sprintf("ALTER TABLE run_errors DELETE WHERE run_id = '%s'", runID),
	); err != nil {
		t.Logf("cleanup DELETE failed (non-fatal): %v", err)
	}
}

// TestInsertSystemErrors_WritesAndReadsBack inserts a synthetic SystemErrorRow,
// reads it back, and asserts values match. Uses a distinctive message to
// identify the row among potentially concurrent test data.
func TestInsertSystemErrors_WritesAndReadsBack(t *testing.T) {
	ch := newTestCHClient(t)
	ctx := context.Background()

	// Use a unique marker in the message to identify our row.
	marker := uuid.New().String()
	now := time.Now().UTC().Truncate(time.Millisecond)

	row := SystemErrorRow{
		OccurredAt: now,
		Source:     SysErrSrcHandlerPanic,
		Severity:   SeverityCritical,
		Message:    "integration-test-marker:" + marker,
		Details:    `{"test":true,"marker":"` + marker + `"}`,
		Component:  CompWeb,
	}

	if err := ch.InsertSystemErrors(ctx, []SystemErrorRow{row}); err != nil {
		t.Fatalf("InsertSystemErrors: %v", err)
	}

	// Read back: filter by source and scan for our marker in message.
	got, err := ch.FetchSystemErrors(ctx, SystemErrorFilter{
		Source: SysErrSrcHandlerPanic,
		Limit:  100,
	})
	if err != nil {
		t.Fatalf("FetchSystemErrors: %v", err)
	}

	var found *SystemErrorRow
	for i := range got {
		if got[i].Message == "integration-test-marker:"+marker {
			found = &got[i]
			break
		}
	}
	if found == nil {
		t.Fatalf("inserted row with marker %s not found in FetchSystemErrors result", marker)
	}

	assertEq(t, "Source", found.Source, SysErrSrcHandlerPanic)
	assertEq(t, "Severity", found.Severity, SeverityCritical)
	assertEq(t, "Component", found.Component, CompWeb)

	// Best-effort cleanup via partition drop is not possible here (system_errors
	// is partitioned by toYYYYMM, shared with other rows). Log only.
	t.Logf("note: integration test row in system_errors with message %q will TTL after 3 months", found.Message)
}

// TestFetchRunErrors_ReturnsInsertedRow inserts a row then fetches it
// by run_id filter and asserts it is the first result.
func TestFetchRunErrors_ReturnsInsertedRow(t *testing.T) {
	ch := newTestCHClient(t)
	ctx := context.Background()

	runID := uuid.New()
	jobID := uuid.New()

	row := RunErrorRow{
		RunID:      runID,
		JobID:      jobID,
		OccurredAt: time.Now().UTC().Truncate(time.Millisecond),
		Source:     RunErrSrcEngineRunFailed,
		Phase:      RunErrPhaseInProjection,
		Severity:   SeverityError,
		Message:    "fetch test",
		Details:    "{}",
	}

	if err := ch.InsertRunErrors(ctx, []RunErrorRow{row}); err != nil {
		t.Fatalf("InsertRunErrors: %v", err)
	}

	got, err := ch.FetchRunErrors(ctx, RunErrorFilter{RunID: runID})
	if err != nil {
		t.Fatalf("FetchRunErrors: %v", err)
	}
	if len(got) == 0 {
		t.Fatal("expected at least one row")
	}
	if got[0].RunID != runID {
		t.Errorf("first row RunID = %v, want %v", got[0].RunID, runID)
	}

	// Cleanup
	_ = ch.conn.Exec(ctx,
		fmt.Sprintf("ALTER TABLE run_errors DELETE WHERE run_id = '%s'", runID),
	)
}

// TestFetchSystemErrors_ReturnsInsertedRow inserts a system_errors row and
// fetches it back via source filter.
func TestFetchSystemErrors_ReturnsInsertedRow(t *testing.T) {
	ch := newTestCHClient(t)
	ctx := context.Background()

	marker := uuid.New().String()
	row := SystemErrorRow{
		OccurredAt: time.Now().UTC().Truncate(time.Millisecond),
		Source:     SysErrSrcPrune,
		Severity:   SeverityWarning,
		Message:    "fetch-test-marker:" + marker,
		Details:    "{}",
		Component:  CompPrune,
	}

	if err := ch.InsertSystemErrors(ctx, []SystemErrorRow{row}); err != nil {
		t.Fatalf("InsertSystemErrors: %v", err)
	}

	got, err := ch.FetchSystemErrors(ctx, SystemErrorFilter{Source: SysErrSrcPrune})
	if err != nil {
		t.Fatalf("FetchSystemErrors: %v", err)
	}

	var found bool
	for _, r := range got {
		if r.Message == "fetch-test-marker:"+marker {
			found = true
			break
		}
	}
	if !found {
		t.Errorf("inserted system_errors row with marker %s not found in fetch results", marker)
	}
}

// assertEq is a typed equality helper for integration test assertions.
func assertEq[T comparable](t *testing.T, field string, got, want T) {
	t.Helper()
	if got != want {
		t.Errorf("%s: got %v, want %v", field, got, want)
	}
}
