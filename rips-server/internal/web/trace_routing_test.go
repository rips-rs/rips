package web

// trace_routing_test.go — unit tests for ClickHouse-only trace dispatch
// (resolveTracePolicyWithLoader and resolveTracedPoliciesWithLoader).

import (
	"context"
	"errors"
	"testing"

	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

// stubConn is a minimal non-nil driver.Conn placeholder for unit tests that
// stub the loader function directly.
type stubConn struct{ driver.Conn }

func TestResolveTracePolicy_ReturnsClickHouseBundle(t *testing.T) {
	want := &catalog.TraceBundle{
		Records: []catalog.CalculationRecord{{Month: 1, Field: "eom_account_value", Value: 100.0}},
	}
	runID := uuid.New()
	var gotUUID uuid.UUID
	got, err := resolveTracePolicyWithLoader(
		context.Background(),
		stubConn{},
		runID.String(),
		"P001",
		"v1",
		func(_ context.Context, _ driver.Conn, u uuid.UUID, _, _ string) (*catalog.TraceBundle, error) {
			gotUUID = u
			return want, nil
		},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if gotUUID != runID {
		t.Errorf("runUUID = %v, want %v", gotUUID, runID)
	}
	if got != want {
		t.Errorf("got %v, want %v", got, want)
	}
}

func TestResolveTracePolicy_NilConnReturnsErrNilConn(t *testing.T) {
	called := false
	_, err := resolveTracePolicyWithLoader(
		context.Background(),
		nil,
		uuid.New().String(),
		"P001",
		"v1",
		func(_ context.Context, _ driver.Conn, _ uuid.UUID, _, _ string) (*catalog.TraceBundle, error) {
			called = true
			return nil, nil
		},
	)
	if !errors.Is(err, errNilConn) {
		t.Fatalf("got err=%v, want errNilConn", err)
	}
	if called {
		t.Error("loader must not be called when conn is nil")
	}
}

func TestResolveTracePolicy_EmptyRecordsReturnsNil(t *testing.T) {
	got, err := resolveTracePolicyWithLoader(
		context.Background(),
		stubConn{},
		uuid.New().String(),
		"P001",
		"v1",
		func(_ context.Context, _ driver.Conn, _ uuid.UUID, _, _ string) (*catalog.TraceBundle, error) {
			return &catalog.TraceBundle{}, nil
		},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got != nil {
		t.Errorf("expected nil bundle when ClickHouse returns zero records, got %v", got)
	}
}

func TestResolveTracePolicy_MalformedUUIDReturnsNil(t *testing.T) {
	called := false
	got, err := resolveTracePolicyWithLoader(
		context.Background(),
		stubConn{},
		"not-a-uuid",
		"P001",
		"v1",
		func(_ context.Context, _ driver.Conn, _ uuid.UUID, _, _ string) (*catalog.TraceBundle, error) {
			called = true
			return nil, nil
		},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got != nil {
		t.Errorf("expected nil bundle for malformed UUID, got %v", got)
	}
	if called {
		t.Error("loader must not be called for malformed UUID")
	}
}

func TestResolveTracedPolicies_ReturnsClickHouseList(t *testing.T) {
	runID := uuid.New()
	got, err := resolveTracedPoliciesWithLoader(
		context.Background(),
		stubConn{},
		runID,
		func(_ context.Context, _ driver.Conn, _ uuid.UUID) ([]string, error) {
			return []string{"P001", "P002"}, nil
		},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(got) != 2 || got[0] != "P001" || got[1] != "P002" {
		t.Errorf("got %v, want [P001 P002]", got)
	}
}

func TestResolveTracedPolicies_NilConnReturnsErrNilConn(t *testing.T) {
	_, err := resolveTracedPoliciesWithLoader(
		context.Background(),
		nil,
		uuid.New(),
		func(_ context.Context, _ driver.Conn, _ uuid.UUID) ([]string, error) {
			return nil, nil
		},
	)
	if !errors.Is(err, errNilConn) {
		t.Fatalf("got err=%v, want errNilConn", err)
	}
}

func TestResolveTracePolicyMonths_EmptyBundlePreservedForExistingPolicy(t *testing.T) {
	emptyExisting := &catalog.TraceBundle{PolicyID: "P001"}
	got, err := resolveTracePolicyMonthsWithLoader(
		context.Background(),
		stubConn{},
		uuid.New().String(),
		"P001",
		"v1",
		func(_ context.Context, _ driver.Conn, _ uuid.UUID, _, _ string) (*catalog.TraceBundle, error) {
			return emptyExisting, nil
		},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got != emptyExisting {
		t.Fatalf("expected non-nil empty TraceBundle to be preserved for month view, got %v", got)
	}
}

func TestResolveTracePolicyMonths_NilBundleReturnsNil(t *testing.T) {
	got, err := resolveTracePolicyMonthsWithLoader(
		context.Background(),
		stubConn{},
		uuid.New().String(),
		"MISSING",
		"v1",
		func(_ context.Context, _ driver.Conn, _ uuid.UUID, _, _ string) (*catalog.TraceBundle, error) {
			return nil, nil
		},
	)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got != nil {
		t.Fatalf("expected nil bundle for nonexistent policy, got %v", got)
	}
}
