package web

// trace_dispatch.go — ClickHouse-only dispatch helpers for the Stage 3 trace viewer.
//
// All four trace handlers (runTraceIndex, runTracePolicy, runTraceMonth,
// runTraceField) read directly from ClickHouse via these helpers. The helpers
// accept injected loaders so tests can exercise the routing without live
// ClickHouse connectivity.

import (
	"context"
	"errors"

	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// errNilConn is the sentinel error returned by resolveTracePolicy and
// resolveTracedPolicies when the ClickHouse connection is nil (server not
// configured). Handlers map this to HTTP 503.
var errNilConn = errors.New("ClickHouse connection is nil — server not configured for ClickHouse")

// connOrNil returns the raw clickhouse.Conn from the CH client, or nil when
// the client is nil. Allows dispatch helpers to be called unconditionally
// by handlers without a nil-deref risk.
func connOrNil(ch *ledger.CHClient) driver.Conn {
	if ch == nil {
		return nil
	}
	return ch.Conn()
}

// resolveTracePolicy loads a policy's trace bundle from ClickHouse.
//
// Returns (nil, errNilConn) when conn is nil (handler renders HTTP 503).
// Returns (nil, nil) when runID is not a valid UUID or ClickHouse has no rows
// for this policy (handler renders HTTP 404).
func resolveTracePolicy(
	ctx context.Context,
	conn driver.Conn,
	dataDir string,
	runID string,
	policyID string,
	engineVersion string,
) (*catalog.TraceBundle, error) {
	return resolveTracePolicyWithLoader(
		ctx, conn, runID, policyID, engineVersion,
		func(ctx context.Context, conn driver.Conn, runUUID uuid.UUID, pid, ev string) (*catalog.TraceBundle, error) {
			return catalog.LoadPolicyTraceFromClickhouseInDir(ctx, conn, runUUID, pid, ev, dataDir)
		},
	)
}

// resolveTracePolicyMonths loads a policy's trace bundle from ClickHouse
// filtered to a small set of months (e.g. [m] for runTraceMonth or [m-1, m]
// for runTraceField) instead of transferring all 600 months.
//
// Unlike the unfiltered resolveTracePolicy, a non-nil bundle with zero Records
// is preserved: LoadPolicyTraceMonthsFromClickhouseInDir only returns a non-nil
// empty bundle after confirming the policy exists in ClickHouse for other
// months, allowing runTraceMonth to render an empty page (HTTP 200) instead of
// HTTP 404.
func resolveTracePolicyMonths(
	ctx context.Context,
	conn driver.Conn,
	dataDir string,
	runID string,
	policyID string,
	engineVersion string,
	months []uint32,
) (*catalog.TraceBundle, error) {
	return resolveTracePolicyMonthsWithLoader(
		ctx, conn, runID, policyID, engineVersion,
		func(ctx context.Context, conn driver.Conn, runUUID uuid.UUID, pid, ev string) (*catalog.TraceBundle, error) {
			return catalog.LoadPolicyTraceMonthsFromClickhouseInDir(ctx, conn, runUUID, pid, ev, dataDir, months)
		},
	)
}

// resolveTracePolicyMonthsWithLoader is the testable form of
// resolveTracePolicyMonths, preserving a non-nil empty *catalog.TraceBundle
// returned by the month-filtered loader.
func resolveTracePolicyMonthsWithLoader(
	ctx context.Context,
	conn driver.Conn,
	runID string,
	policyID string,
	engineVersion string,
	chLoader func(ctx context.Context, conn driver.Conn, runUUID uuid.UUID, policyID, engineVersion string) (*catalog.TraceBundle, error),
) (*catalog.TraceBundle, error) {
	if conn == nil {
		return nil, errNilConn
	}
	runUUID, parseErr := uuid.Parse(runID)
	if parseErr != nil {
		return nil, nil
	}
	chBundle, chErr := chLoader(ctx, conn, runUUID, policyID, engineVersion)
	if chErr != nil {
		return nil, chErr
	}
	return chBundle, nil
}

// resolveTracePolicyWithLoader is the testable form of resolveTracePolicy,
// accepting an injected ClickHouse loader.
func resolveTracePolicyWithLoader(
	ctx context.Context,
	conn driver.Conn,
	runID string,
	policyID string,
	engineVersion string,
	chLoader func(ctx context.Context, conn driver.Conn, runUUID uuid.UUID, policyID, engineVersion string) (*catalog.TraceBundle, error),
) (*catalog.TraceBundle, error) {
	if conn == nil {
		return nil, errNilConn
	}
	runUUID, parseErr := uuid.Parse(runID)
	if parseErr != nil {
		return nil, nil
	}
	chBundle, chErr := chLoader(ctx, conn, runUUID, policyID, engineVersion)
	if chErr != nil {
		return nil, chErr
	}
	if chBundle == nil || len(chBundle.Records) == 0 {
		return nil, nil
	}
	return chBundle, nil
}

// resolveTracedPolicies lists traced policies for a run from ClickHouse.
//
// Returns (nil, errNilConn) when conn is nil (handler renders HTTP 503).
// Returns (nil, nil) when ClickHouse has no rows — handler renders the
// "no trace data" view.
func resolveTracedPolicies(
	ctx context.Context,
	conn driver.Conn,
	runUUID uuid.UUID,
) ([]string, error) {
	return resolveTracedPoliciesWithLoader(
		ctx, conn, runUUID,
		func(ctx context.Context, conn driver.Conn, runUUID uuid.UUID) ([]string, error) {
			return catalog.ListTracedPoliciesFromClickhouse(ctx, conn, runUUID)
		},
	)
}

// resolveTracedPoliciesWithLoader is the testable form of resolveTracedPolicies,
// accepting an injected ClickHouse list loader.
func resolveTracedPoliciesWithLoader(
	ctx context.Context,
	conn driver.Conn,
	runUUID uuid.UUID,
	chListLoader func(ctx context.Context, conn driver.Conn, runUUID uuid.UUID) ([]string, error),
) ([]string, error) {
	if conn == nil {
		return nil, errNilConn
	}
	return chListLoader(ctx, conn, runUUID)
}
