package web

import (
	"bytes"
	"context"
	"fmt"
	"html/template"
	"log/slog"
	"net/http"
	"runtime/debug"
	"sync"
	"time"

	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// ctxKeyTemplateErrorHandled is a context key set by writeTemplateError.
// When present, captureResponseWriter.onError skips writing an additional
// http_handler_5xx row — preventing the duplicate row that would otherwise
// result from a template failure that already wrote a template_render_failure
// row. See design.md "Template render failure interception".
type ctxKeyTemplateErrorHandled struct{}

// captureResponseWriter wraps http.ResponseWriter to intercept WriteHeader
// calls. When the response status is >= 500, the onError callback is fired
// exactly once. Subsequent WriteHeader calls pass through to the underlying
// writer but do not re-fire onError (idempotency guarantee).
//
// The req field is used by onError to consult the request context for the
// ctxKeyTemplateErrorHandled sentinel before writing a system_errors row.
type captureResponseWriter struct {
	http.ResponseWriter
	statusCode    int
	headerWritten bool
	onError       func(status int)
	// req is the in-flight request. onError reads its context to check for
	// the ctxKeyTemplateErrorHandled sentinel before writing a system_errors row.
	req *http.Request
}

// WriteHeader intercepts the status code. If >= 500, onError fires (once).
// All calls are forwarded to the underlying ResponseWriter.
func (crw *captureResponseWriter) WriteHeader(code int) {
	if !crw.headerWritten {
		crw.statusCode = code
		crw.headerWritten = true
		if code >= 500 && crw.onError != nil {
			// Check whether a more specific row (template_render_failure) was
			// already written by writeTemplateError for this request.
			if crw.req == nil || crw.req.Context().Value(ctxKeyTemplateErrorHandled{}) == nil {
				crw.onError(code)
			}
		}
	}
	crw.ResponseWriter.WriteHeader(code)
}

// Write triggers an implicit WriteHeader(200) if the header has not been
// written yet, then delegates to the underlying ResponseWriter.
func (crw *captureResponseWriter) Write(b []byte) (int, error) {
	if !crw.headerWritten {
		crw.WriteHeader(http.StatusOK)
	}
	return crw.ResponseWriter.Write(b)
}

// Flush delegates to the underlying ResponseWriter if it satisfies
// http.Flusher. SSE handlers rely on Flush to push events to the client.
func (crw *captureResponseWriter) Flush() {
	if f, ok := crw.ResponseWriter.(http.Flusher); ok {
		f.Flush()
	}
}

// Unwrap returns the underlying ResponseWriter so http.NewResponseController
// can walk middleware wrappers (e.g. to clear SSE write deadlines).
func (crw *captureResponseWriter) Unwrap() http.ResponseWriter {
	return crw.ResponseWriter
}

var templateBufPool = sync.Pool{
	New: func() any {
		return bytes.NewBuffer(make([]byte, 0, 16*1024))
	},
}

// renderTemplate buffers tmpl.ExecuteTemplate into a pooled bytes.Buffer before
// writing response headers or body. If template execution fails mid-render,
// nothing has been flushed to w, so writeTemplateError sends a clean HTTP 500
// instead of corrupted partial HTML under HTTP 200.
func renderTemplate(
	w http.ResponseWriter,
	errWriter *ledger.ErrorWriter,
	r *http.Request,
	tmpl *template.Template,
	entryName string,
	tmplName string,
	data any,
) {
	buf := templateBufPool.Get().(*bytes.Buffer)
	buf.Reset()
	defer func() {
		if buf.Cap() <= 1<<20 {
			templateBufPool.Put(buf)
		}
	}()

	if err := tmpl.ExecuteTemplate(buf, entryName, data); err != nil {
		writeTemplateError(w, errWriter, r, tmplName, err)
		return
	}

	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	if _, err := w.Write(buf.Bytes()); err != nil {
		writeTemplateError(w, errWriter, r, tmplName, err)
	}
}

// writeTemplateError is called in place of the bare slog.Error pattern when
// a template.Execute call fails. It:
//  1. Logs the error.
//  2. Writes a template_render_failure system_errors row.
//  3. Sets ctxKeyTemplateErrorHandled on the request context so
//     captureResponseWriter.onError does not fire a duplicate http_handler_5xx row.
//  4. Writes HTTP 500 to the client via http.Error.
//
// The context mutation uses *r = *r.WithContext(...) — the design.md
// approach for in-place request pointer updates inside handlers.
func writeTemplateError(w http.ResponseWriter, errWriter *ledger.ErrorWriter, r *http.Request, tmplName string, err error) {
	slog.Error("template execute failed", "template", tmplName, "error", err)
	ctx, cancel := context.WithTimeout(r.Context(), 2*time.Second)
	defer cancel()
	errWriter.WriteSystemError(ctx, ledger.SystemErrorRow{
		OccurredAt: time.Now().UTC(),
		Source:     ledger.SysErrSrcTemplateRender,
		Severity:   ledger.SeverityError,
		Component:  ledger.CompWeb,
		Message:    err.Error(),
		Details:    ledger.RunErrorDetails(map[string]any{"template": tmplName}),
	})
	// Suppress the duplicate http_handler_5xx row from captureResponseWriter.
	*r = *r.WithContext(context.WithValue(r.Context(), ctxKeyTemplateErrorHandled{}, true))
	http.Error(w, "Internal error", http.StatusInternalServerError)
}

// errorCaptureRecoverer returns a chi-compatible middleware that:
//  1. Wraps the response writer in a captureResponseWriter to intercept
//     non-panic 5xx responses.
//  2. Defers a recover() to catch handler panics, writes a
//     http_handler_panic system_errors row (with a 2-second CH write
//     timeout), and renders HTTP 500 with X-Content-Type-Options: nosniff.
//
// It replaces chi's middleware.Recoverer so that panics and 5xx responses
// are captured in system_errors without requiring a second middleware in
// the chain.
func errorCaptureRecoverer(errWriter *ledger.ErrorWriter) func(http.Handler) http.Handler {
	return func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			// panicWritten is set true after the recover path writes its row,
			// so the captureResponseWriter.onError doesn't write a second row
			// for the same request when the panic handler calls WriteHeader(500).
			panicWritten := false

			crw := &captureResponseWriter{
				ResponseWriter: w,
				req:            r,
				onError: func(status int) {
					if panicWritten {
						return
					}
					// Non-panic 5xx: write http_handler_5xx row.
					writeCtx, cancel := context.WithTimeout(r.Context(), 2*time.Second)
					defer cancel()
					errWriter.WriteSystemError(writeCtx, ledger.SystemErrorRow{
						OccurredAt: time.Now().UTC(),
						Source:     ledger.SysErrSrcHandler5xx,
						Severity:   ledger.SeverityError,
						Component:  ledger.CompWeb,
						Message:    fmt.Sprintf("handler returned HTTP %d", status),
					})
				},
			}

			defer func() {
				if rec := recover(); rec != nil {
					panicWritten = true
					stack := debug.Stack()

					// 2-second timeout for the CH write — we must not block
					// the HTTP response path indefinitely.
					writeCtx, cancel := context.WithTimeout(r.Context(), 2*time.Second)
					defer cancel()

					msg := fmt.Sprintf("%v", rec)
					errWriter.WriteSystemError(writeCtx, ledger.SystemErrorRow{
						OccurredAt: time.Now().UTC(),
						Source:     ledger.SysErrSrcHandlerPanic,
						Severity:   ledger.SeverityCritical,
						Component:  ledger.CompWeb,
						Message:    msg,
						Details:    ledger.RunErrorDetails(map[string]any{"stack": string(stack)}),
					})

					slog.Error("http handler panic recovered",
						"error", msg,
						"stack", string(stack),
					)

					// Render the 500 response. The header may not have been sent yet.
					w.Header().Set("X-Content-Type-Options", "nosniff")
					if r.Header.Get("Accept") == "application/json" {
						w.Header().Set("Content-Type", "application/json")
						w.WriteHeader(http.StatusInternalServerError)
						_, _ = fmt.Fprintf(w, `{"error":"Internal Server Error"}`)
					} else {
						http.Error(w, "Internal Server Error", http.StatusInternalServerError)
					}
				}
			}()

			next.ServeHTTP(crw, r)
		})
	}
}
