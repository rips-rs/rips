package web

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// --- stub errorSink for test ---

type recordedSink struct {
	mu      sync.Mutex
	runRows []ledger.RunErrorRow
	sysRows []ledger.SystemErrorRow
}

func (s *recordedSink) InsertRunErrors(_ context.Context, rows []ledger.RunErrorRow) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.runRows = append(s.runRows, rows...)
	return nil
}

func (s *recordedSink) InsertSystemErrors(_ context.Context, rows []ledger.SystemErrorRow) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.sysRows = append(s.sysRows, rows...)
	return nil
}

func newRecordedWriter() (*ledger.ErrorWriter, *recordedSink) {
	s := &recordedSink{}
	w := ledger.NewErrorWriterFromSink(s)
	return w, s
}

// --- captureResponseWriter tests ---

func TestCaptureResponseWriter_Intercepts500(t *testing.T) {
	rec := httptest.NewRecorder()
	fired := 0
	crw := &captureResponseWriter{
		ResponseWriter: rec,
		onError: func(status int) {
			fired++
		},
	}

	crw.WriteHeader(http.StatusInternalServerError)

	if fired != 1 {
		t.Errorf("expected onError to fire once, got %d", fired)
	}
	if rec.Code != http.StatusInternalServerError {
		t.Errorf("expected underlying recorder to receive 500, got %d", rec.Code)
	}
}

func TestCaptureResponseWriter_NoInterceptFor4xx(t *testing.T) {
	rec := httptest.NewRecorder()
	fired := 0
	crw := &captureResponseWriter{
		ResponseWriter: rec,
		onError:        func(status int) { fired++ },
	}

	crw.WriteHeader(http.StatusNotFound)

	if fired != 0 {
		t.Errorf("expected onError not to fire for 404, got %d calls", fired)
	}
}

func TestCaptureResponseWriter_OnlyFiresOnce(t *testing.T) {
	rec := httptest.NewRecorder()
	fired := 0
	crw := &captureResponseWriter{
		ResponseWriter: rec,
		onError:        func(status int) { fired++ },
	}

	// First WriteHeader wins; subsequent calls should not re-fire onError.
	crw.WriteHeader(http.StatusInternalServerError)
	crw.WriteHeader(http.StatusOK)

	if fired != 1 {
		t.Errorf("expected onError to fire exactly once, got %d", fired)
	}
}

func TestCaptureResponseWriter_ImplicitWriteHeader_200_NoCapture(t *testing.T) {
	rec := httptest.NewRecorder()
	fired := 0
	crw := &captureResponseWriter{
		ResponseWriter: rec,
		onError:        func(status int) { fired++ },
	}

	// Write without explicit WriteHeader — implicit 200.
	_, _ = crw.Write([]byte("ok"))

	if fired != 0 {
		t.Errorf("expected onError not to fire for implicit 200, got %d calls", fired)
	}
}

// --- errorCaptureRecoverer tests ---

func TestErrorCaptureRecoverer_PanicHandler_Returns500_AndWritesRow(t *testing.T) {
	errWriter, sink := newRecordedWriter()

	mw := errorCaptureRecoverer(errWriter)
	handler := mw(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		panic("deliberate test panic")
	}))

	req := httptest.NewRequest(http.MethodGet, "/test", nil)
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)

	if rec.Code != http.StatusInternalServerError {
		t.Errorf("expected 500, got %d", rec.Code)
	}

	sink.mu.Lock()
	defer sink.mu.Unlock()

	if len(sink.sysRows) != 1 {
		t.Fatalf("expected exactly 1 system_errors row, got %d", len(sink.sysRows))
	}
	row := sink.sysRows[0]
	if row.Source != ledger.SysErrSrcHandlerPanic {
		t.Errorf("expected source %q, got %q", ledger.SysErrSrcHandlerPanic, row.Source)
	}
	if row.Severity != ledger.SeverityCritical {
		t.Errorf("expected severity %q, got %q", ledger.SeverityCritical, row.Severity)
	}

	nosniff := rec.Header().Get("X-Content-Type-Options")
	if nosniff != "nosniff" {
		t.Errorf("expected X-Content-Type-Options: nosniff, got %q", nosniff)
	}
}

func TestErrorCaptureRecoverer_NoCapture_For4xx(t *testing.T) {
	errWriter, sink := newRecordedWriter()

	mw := errorCaptureRecoverer(errWriter)
	handler := mw(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusNotFound)
	}))

	req := httptest.NewRequest(http.MethodGet, "/test", nil)
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)

	sink.mu.Lock()
	defer sink.mu.Unlock()

	if len(sink.sysRows) != 0 {
		t.Errorf("expected no system_errors rows for 404, got %d", len(sink.sysRows))
	}
}

func TestErrorCaptureRecoverer_NonPanic500_WritesHttpHandler5xxRow(t *testing.T) {
	errWriter, sink := newRecordedWriter()

	mw := errorCaptureRecoverer(errWriter)
	handler := mw(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusInternalServerError)
	}))

	req := httptest.NewRequest(http.MethodGet, "/test", nil)
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)

	sink.mu.Lock()
	defer sink.mu.Unlock()

	if len(sink.sysRows) != 1 {
		t.Fatalf("expected exactly 1 system_errors row for non-panic 500, got %d", len(sink.sysRows))
	}
	if sink.sysRows[0].Source != ledger.SysErrSrcHandler5xx {
		t.Errorf("expected source %q, got %q", ledger.SysErrSrcHandler5xx, sink.sysRows[0].Source)
	}
	if sink.sysRows[0].Severity != ledger.SeverityError {
		t.Errorf("expected severity %q, got %q", ledger.SeverityError, sink.sysRows[0].Severity)
	}
}

func TestWriteTemplateError_WritesTemplateRenderRow_NoHttpHandler5xxDuplicate(t *testing.T) {
	errWriter, sink := newRecordedWriter()

	req := httptest.NewRequest(http.MethodGet, "/test", nil)
	rec := httptest.NewRecorder()

	// Wrap in captureResponseWriter to simulate middleware wrapping.
	sysRowCount := 0
	crw := &captureResponseWriter{
		ResponseWriter: rec,
		onError: func(status int) {
			sysRowCount++
		},
		req: req,
	}

	writeTemplateError(crw, errWriter, req, "test_template.html", errTestSentinel)

	// The template_render_failure row must be written.
	sink.mu.Lock()
	defer sink.mu.Unlock()

	if len(sink.sysRows) != 1 {
		t.Fatalf("expected 1 system_errors row, got %d", len(sink.sysRows))
	}
	if sink.sysRows[0].Source != ledger.SysErrSrcTemplateRender {
		t.Errorf("expected source %q, got %q", ledger.SysErrSrcTemplateRender, sink.sysRows[0].Source)
	}

	// captureResponseWriter.onError must NOT fire an additional row
	// (context key suppresses the duplicate http_handler_5xx write).
	if sysRowCount != 0 {
		t.Errorf("captureResponseWriter.onError fired %d times, expected 0 (suppressed by context key)", sysRowCount)
	}
}

// errTestSentinel is a simple error used in tests.
var errTestSentinel = &testError{"test template execution failed"}

type testError struct{ msg string }

func (e *testError) Error() string { return e.msg }

// --- time-bound write context test (verifies no hang) ---

func TestErrorCaptureRecoverer_CHWriteUsesShortTimeout(t *testing.T) {
	// slowSink blocks until the context is cancelled so we can verify
	// the middleware's 2-second CH write timeout kicks in without waiting
	// 5s for a real timeout. The sink returns when ctx.Done() fires.
	slow := &slowSink{}
	errWriter := ledger.NewErrorWriterFromSink(slow)

	mw := errorCaptureRecoverer(errWriter)
	handler := mw(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		panic("panic that triggers slow CH write")
	}))

	req := httptest.NewRequest(http.MethodGet, "/test", nil)
	rec := httptest.NewRecorder()

	done := make(chan struct{})
	go func() {
		defer close(done)
		handler.ServeHTTP(rec, req)
	}()

	select {
	case <-done:
		// Good — middleware completed (the 2s CH timeout fired and unblocked WriteSystemError).
	case <-time.After(10 * time.Second):
		t.Error("handler blocked for >10s; CH write context timeout not enforced")
	}
}

// slowSink blocks until the context is cancelled. This simulates a slow
// or unresponsive ClickHouse while still being context-aware so the
// 2-second write timeout in errorCaptureRecoverer can cancel it.
type slowSink struct{}

func (s *slowSink) InsertRunErrors(ctx context.Context, _ []ledger.RunErrorRow) error {
	<-ctx.Done()
	return ctx.Err()
}

func (s *slowSink) InsertSystemErrors(ctx context.Context, _ []ledger.SystemErrorRow) error {
	<-ctx.Done()
	return ctx.Err()
}

// --- panic body format test ---

func TestErrorCaptureRecoverer_PanicBody_ContainsInternalError(t *testing.T) {
	errWriter, _ := newRecordedWriter()

	mw := errorCaptureRecoverer(errWriter)
	handler := mw(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		panic("something broke")
	}))

	req := httptest.NewRequest(http.MethodGet, "/test", nil)
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)

	body := rec.Body.String()
	if !strings.Contains(body, "Internal Server Error") && !strings.Contains(body, "internal server error") && !strings.Contains(body, "Internal error") {
		t.Errorf("panic response body should mention internal error, got: %q", body)
	}
}

func TestCaptureResponseWriter_Unwrap(t *testing.T) {
	rec := httptest.NewRecorder()
	crw := &captureResponseWriter{ResponseWriter: rec}
	if crw.Unwrap() != rec {
		t.Fatalf("Unwrap() = %v, want %v", crw.Unwrap(), rec)
	}
}
