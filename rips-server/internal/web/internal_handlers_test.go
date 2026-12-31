package web

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

type stubProgressHandler struct {
	err       error
	cancelErr error
	cancelled bool
	gotJobID  uuid.UUID
	gotAttID  *uuid.UUID
	gotCount  int
}

func (s *stubProgressHandler) HandleRemoteProgressForAttempt(_ context.Context, jobID uuid.UUID, attemptID *uuid.UUID, events []*engine.ProgressEvent) error {
	s.gotJobID = jobID
	s.gotAttID = attemptID
	s.gotCount = len(events)
	return s.err
}

func (s *stubProgressHandler) IsJobCancelled(_ context.Context, _ uuid.UUID) (bool, error) {
	return s.cancelled, s.cancelErr
}

// TestPostProgress_PropagatesPersistenceCancellationAndStaleAttempt verifies #848:
// remote progress returns 400 on bad attempt header, 503 on persistence failure,
// 200 on valid/duplicate delivery, and 409 on cancelled or stale attempts.
func TestPostProgress_PropagatesPersistenceCancellationAndStaleAttempt(t *testing.T) {
	jobID := uuid.New()
	attID := uuid.New()

	cases := []struct {
		name       string
		attHeader  string
		stub       *stubProgressHandler
		wantStatus int
		wantSubstr string
	}{
		{
			name:       "missing_attempt_header_400",
			attHeader:  "",
			stub:       &stubProgressHandler{},
			wantStatus: http.StatusBadRequest,
			wantSubstr: HeaderAttemptID,
		},
		{
			name:       "invalid_attempt_header_400",
			attHeader:  "not-a-uuid",
			stub:       &stubProgressHandler{},
			wantStatus: http.StatusBadRequest,
			wantSubstr: HeaderAttemptID,
		},
		{
			name:       "nil_attempt_header_400",
			attHeader:  uuid.Nil.String(),
			stub:       &stubProgressHandler{},
			wantStatus: http.StatusBadRequest,
			wantSubstr: HeaderAttemptID,
		},
		{
			name:       "valid_or_duplicate_200",
			attHeader:  attID.String(),
			stub:       &stubProgressHandler{},
			wantStatus: http.StatusOK,
			wantSubstr: `"ok"`,
		},
		{
			name:       "persistence_error_503",
			attHeader:  attID.String(),
			stub:       &stubProgressHandler{err: errors.New("pg down")},
			wantStatus: http.StatusServiceUnavailable,
			wantSubstr: "failed to persist job progress",
		},
		{
			name:       "cancelled_check_error_503",
			attHeader:  attID.String(),
			stub:       &stubProgressHandler{cancelErr: errors.New("pg timeout")},
			wantStatus: http.StatusServiceUnavailable,
			wantSubstr: "failed to verify job status",
		},
		{
			name:       "cancelled_job_409",
			attHeader:  attID.String(),
			stub:       &stubProgressHandler{err: jobs.ErrJobCancelled},
			wantStatus: http.StatusConflict,
			wantSubstr: `"cancel":true`,
		},
		{
			name:       "stale_attempt_409",
			attHeader:  attID.String(),
			stub:       &stubProgressHandler{err: jobs.ErrStaleAttempt},
			wantStatus: http.StatusConflict,
			wantSubstr: `"stale_attempt":true`,
		},
		{
			name:       "invalid_progress_batch_400",
			attHeader:  attID.String(),
			stub:       &stubProgressHandler{err: jobs.ErrInvalidProgressBatch},
			wantStatus: http.StatusBadRequest,
			wantSubstr: "malformed progress batch",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			ih := &internalHandlers{progressHandler: tc.stub}
			r := chi.NewRouter()
			r.Post("/api/internal/jobs/{id}/progress", ih.postProgress)

			raw, _ := json.Marshal([]engine.ProgressEvent{{Type: engine.EventRunCompleted, RunID: uuid.New().String()}})
			req := httptest.NewRequest(http.MethodPost, "/api/internal/jobs/"+jobID.String()+"/progress", bytes.NewReader(raw))
			req.Header.Set("Content-Type", "application/json")
			if tc.attHeader != "" {
				req.Header.Set(HeaderAttemptID, tc.attHeader)
			}
			rec := httptest.NewRecorder()
			r.ServeHTTP(rec, req)

			if rec.Code != tc.wantStatus {
				t.Fatalf("status = %d, want %d; body=%s", rec.Code, tc.wantStatus, rec.Body.String())
			}
			if !strings.Contains(rec.Body.String(), tc.wantSubstr) {
				t.Errorf("body %q missing %q", rec.Body.String(), tc.wantSubstr)
			}
			if tc.wantStatus != http.StatusBadRequest {
				if tc.stub.gotJobID != jobID || tc.stub.gotCount != 1 {
					t.Errorf("handler received job=%s count=%d, want %s/1", tc.stub.gotJobID, tc.stub.gotCount, jobID)
				}
				if tc.stub.gotAttID == nil || *tc.stub.gotAttID != attID {
					t.Errorf("handler received attemptID=%v, want %s", tc.stub.gotAttID, attID)
				}
			}
		})
	}
}
