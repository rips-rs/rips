package web

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// ── stub errorFetcher ────────────────────────────────────────────────────────

// stubErrorFetcher implements errorFetcher without a live ClickHouse connection.
// It records the filters it receives and returns synthetic rows or a configured error.
type stubErrorFetcher struct {
	// run errors
	runRows      []ledger.RunErrorRow
	runErr       error
	capturedRunF ledger.RunErrorFilter

	// system errors
	sysRows      []ledger.SystemErrorRow
	sysErr       error
	capturedSysF ledger.SystemErrorFilter
}

func (s *stubErrorFetcher) FetchRunErrors(_ context.Context, f ledger.RunErrorFilter) ([]ledger.RunErrorRow, error) {
	s.capturedRunF = f
	return s.runRows, s.runErr
}

func (s *stubErrorFetcher) FetchSystemErrors(_ context.Context, f ledger.SystemErrorFilter) ([]ledger.SystemErrorRow, error) {
	s.capturedSysF = f
	return s.sysRows, s.sysErr
}

// newErrorsHandler builds a minimal pageHandlers suitable for errors-page tests.
// It uses the provided errorFetcher stub and a no-op ErrorWriter.
func newErrorsHandler(fetcher errorFetcher) *pageHandlers {
	errWriter := ledger.NewErrorWriterFromSink(&recordedSink{})
	return &pageHandlers{
		errWriter: errWriter,
		chFetcher: fetcher,
	}
}

// ── run errors page tests ────────────────────────────────────────────────────

// TestErrorsRunsPage_RendersRows verifies that when FetchRunErrors returns rows,
// the handler renders HTTP 200 and includes each row's run_id in the body.
func TestErrorsRunsPage_RendersRows(t *testing.T) {
	id1 := uuid.MustParse("11111111-1111-1111-1111-111111111111")
	id2 := uuid.MustParse("22222222-2222-2222-2222-222222222222")
	stub := &stubErrorFetcher{
		runRows: []ledger.RunErrorRow{
			{RunID: id1, JobID: uuid.New(), OccurredAt: time.Now().UTC(), Source: ledger.RunErrSrcEngineRunFailed, Phase: ledger.RunErrPhaseInProjection, Severity: ledger.SeverityCritical, Message: "first error"},
			{RunID: id2, JobID: uuid.New(), OccurredAt: time.Now().UTC(), Source: ledger.RunErrSrcEngineValidation, Phase: ledger.RunErrPhasePostRun, Severity: ledger.SeverityError, Message: "second error"},
		},
	}

	p := newErrorsHandler(stub)
	req := httptest.NewRequest(http.MethodGet, "/errors/runs", nil)
	rec := httptest.NewRecorder()
	p.errorsRunsPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d", rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, id1.String()) {
		t.Errorf("response body missing run_id %s", id1)
	}
	if !strings.Contains(body, id2.String()) {
		t.Errorf("response body missing run_id %s", id2)
	}
}

// TestErrorsRunsPage_CHUnavailable_RendersEmptyPageWithBanner verifies that when
// the fetcher is nil (CH unavailable), the handler renders HTTP 200 (not 500)
// and includes the unavailability banner text.
func TestErrorsRunsPage_CHUnavailable_RendersEmptyPageWithBanner(t *testing.T) {
	p := newErrorsHandler(nil) // nil fetcher = CH unavailable
	req := httptest.NewRequest(http.MethodGet, "/errors/runs", nil)
	rec := httptest.NewRecorder()
	p.errorsRunsPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d (CH unavailable must not produce 500)", rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, "unavailable") && !strings.Contains(body, "Unavailable") {
		t.Errorf("response body missing unavailability banner text, got:\n%s", body)
	}
}

// TestErrorsRunsPage_FetchError_RendersEmptyPageWithBanner verifies that when
// FetchRunErrors returns an error, the handler renders HTTP 200 with the banner.
func TestErrorsRunsPage_FetchError_RendersEmptyPageWithBanner(t *testing.T) {
	stub := &stubErrorFetcher{runErr: errors.New("clickhouse timeout")}
	p := newErrorsHandler(stub)
	req := httptest.NewRequest(http.MethodGet, "/errors/runs", nil)
	rec := httptest.NewRecorder()
	p.errorsRunsPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200 on CH error, got %d", rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, "unavailable") && !strings.Contains(body, "Unavailable") {
		t.Errorf("response body missing unavailability banner text on CH error, got:\n%s", body)
	}
}

// TestErrorsRunsPage_FilterByRunID_PassedToFetch verifies that a ?run_id=<uuid>
// query param is parsed and forwarded to FetchRunErrors as RunID.
func TestErrorsRunsPage_FilterByRunID_PassedToFetch(t *testing.T) {
	wantRunID := uuid.MustParse("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
	stub := &stubErrorFetcher{}
	p := newErrorsHandler(stub)

	req := httptest.NewRequest(http.MethodGet, "/errors/runs?run_id="+wantRunID.String(), nil)
	rec := httptest.NewRecorder()
	p.errorsRunsPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d", rec.Code)
	}
	if stub.capturedRunF.RunID != wantRunID {
		t.Errorf("FetchRunErrors received RunID %v, want %v", stub.capturedRunF.RunID, wantRunID)
	}
}

// TestErrorsRunsPage_InvalidRunID_TreatedAsNoFilter verifies that an invalid
// run_id query param is silently ignored (no filter applied) rather than 400.
func TestErrorsRunsPage_InvalidRunID_TreatedAsNoFilter(t *testing.T) {
	stub := &stubErrorFetcher{}
	p := newErrorsHandler(stub)

	req := httptest.NewRequest(http.MethodGet, "/errors/runs?run_id=not-a-uuid", nil)
	rec := httptest.NewRecorder()
	p.errorsRunsPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200 for invalid run_id (treated as absent), got %d", rec.Code)
	}
	if stub.capturedRunF.RunID != uuid.Nil {
		t.Errorf("expected uuid.Nil for invalid run_id, got %v", stub.capturedRunF.RunID)
	}
}

// TestErrorsRunsPage_LimitClamping_Max1000 verifies that ?limit=99999 is
// clamped to 1000 before being passed to FetchRunErrors.
func TestErrorsRunsPage_LimitClamping_Max1000(t *testing.T) {
	stub := &stubErrorFetcher{}
	p := newErrorsHandler(stub)

	req := httptest.NewRequest(http.MethodGet, "/errors/runs?limit=99999", nil)
	rec := httptest.NewRecorder()
	p.errorsRunsPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d", rec.Code)
	}
	if stub.capturedRunF.Limit > 1000 {
		t.Errorf("Limit not clamped: got %d, want <= 1000", stub.capturedRunF.Limit)
	}
}

// ── system errors page tests ─────────────────────────────────────────────────

// TestErrorsSystemPage_RendersRows verifies that when FetchSystemErrors returns
// rows, the handler renders HTTP 200 and includes each row's message in the body.
func TestErrorsSystemPage_RendersRows(t *testing.T) {
	stub := &stubErrorFetcher{
		sysRows: []ledger.SystemErrorRow{
			{OccurredAt: time.Now().UTC(), Source: ledger.SysErrSrcHandlerPanic, Severity: ledger.SeverityCritical, Message: "handler panicked", Component: ledger.CompWeb},
			{OccurredAt: time.Now().UTC(), Source: ledger.SysErrSrcHandler5xx, Severity: ledger.SeverityError, Message: "handler returned 503", Component: ledger.CompWeb},
		},
	}

	p := newErrorsHandler(stub)
	req := httptest.NewRequest(http.MethodGet, "/errors/system", nil)
	rec := httptest.NewRecorder()
	p.errorsSystemPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d", rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, "handler panicked") {
		t.Errorf("response body missing first row message, got:\n%s", body)
	}
	if !strings.Contains(body, "handler returned 503") {
		t.Errorf("response body missing second row message, got:\n%s", body)
	}
}

// TestErrorsSystemPage_CHUnavailable_RendersEmptyPageWithBanner verifies that
// a nil fetcher (CH unavailable) renders HTTP 200 with the unavailability banner.
func TestErrorsSystemPage_CHUnavailable_RendersEmptyPageWithBanner(t *testing.T) {
	p := newErrorsHandler(nil) // nil fetcher = CH unavailable
	req := httptest.NewRequest(http.MethodGet, "/errors/system", nil)
	rec := httptest.NewRecorder()
	p.errorsSystemPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d (CH unavailable must not produce 500)", rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, "unavailable") && !strings.Contains(body, "Unavailable") {
		t.Errorf("response body missing unavailability banner text, got:\n%s", body)
	}
}

// TestErrorsSystemPage_FetchError_RendersEmptyPageWithBanner verifies that when
// FetchSystemErrors returns an error, the handler renders HTTP 200 with the banner.
func TestErrorsSystemPage_FetchError_RendersEmptyPageWithBanner(t *testing.T) {
	stub := &stubErrorFetcher{sysErr: errors.New("clickhouse down")}
	p := newErrorsHandler(stub)
	req := httptest.NewRequest(http.MethodGet, "/errors/system", nil)
	rec := httptest.NewRecorder()
	p.errorsSystemPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200 on CH error, got %d", rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, "unavailable") && !strings.Contains(body, "Unavailable") {
		t.Errorf("response body missing unavailability banner text on CH error, got:\n%s", body)
	}
}

// TestErrorsSystemPage_FilterBySource_PassedToFetch verifies that a ?source=
// query param is forwarded to FetchSystemErrors as Source.
func TestErrorsSystemPage_FilterBySource_PassedToFetch(t *testing.T) {
	stub := &stubErrorFetcher{}
	p := newErrorsHandler(stub)

	req := httptest.NewRequest(http.MethodGet, "/errors/system?source="+ledger.SysErrSrcHandlerPanic, nil)
	rec := httptest.NewRecorder()
	p.errorsSystemPage(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d", rec.Code)
	}
	if stub.capturedSysF.Source != ledger.SysErrSrcHandlerPanic {
		t.Errorf("FetchSystemErrors received Source %q, want %q", stub.capturedSysF.Source, ledger.SysErrSrcHandlerPanic)
	}
}
