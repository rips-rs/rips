package web

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

func TestCmdkSearch_CatalogRunsLinkToRunsRoute(t *testing.T) {
	runID := uuid.New().String()
	cat := &catalog.InspectCatalog{
		Runs: []catalog.Run{
			{RunID: runID, RunName: "Q4 Valuation Baseline", Status: "completed"},
		},
	}
	p := &pageHandlers{}
	p.catalog.Store(cat)
	p.catalogRefreshedAt.Store(time.Now().UnixNano())

	req := httptest.NewRequest(http.MethodGet, "/api/cmdk/search?q=Valuation", nil)
	rec := httptest.NewRecorder()
	p.cmdkSearch(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rec.Code, rec.Body.String())
	}
	var results []cmdkResult
	if err := json.Unmarshal(rec.Body.Bytes(), &results); err != nil {
		t.Fatalf("decode cmdk results: %v", err)
	}
	if len(results) != 1 {
		t.Fatalf("got %d results, want 1: %+v", len(results), results)
	}
	wantHref := "/runs/" + runID
	if results[0].Href != wantHref {
		t.Fatalf("cmdk run Href = %q, want %q (not broken /jobs/<run_id>)", results[0].Href, wantHref)
	}
}

func TestParseInt64_StrictAndBuildExtractDetailRuns(t *testing.T) {
	if n, err := parseInt64(" 42 "); err != nil || n != 42 {
		t.Fatalf("parseInt64(' 42 ') = (%d, %v), want (42, nil)", n, err)
	}
	for _, bad := range []string{"", "12abc", "1.5", "not-a-num"} {
		if _, err := parseInt64(bad); err == nil {
			t.Errorf("parseInt64(%q) expected error, got nil", bad)
		}
	}

	jobID := uuid.New()
	runID := uuid.New()
	runName := "Q4 Extract Run"
	policies := 500
	elapsed := int64(2500)
	matched := []jobs.Job{
		{
			ID:             jobID,
			RunID:          &runID,
			RunName:        &runName,
			ProjectionDate: "2026-01-01",
			Status:         jobs.StatusCompleted,
			PoliciesTotal:  &policies,
			ElapsedMs:      &elapsed,
		},
	}
	links := buildExtractDetailRuns(matched, nil)
	if len(links) != 1 {
		t.Fatalf("len(links) = %d, want 1", len(links))
	}
	if links[0].JobID != jobID.String() || links[0].Run.RunID != runID.String() || links[0].Run.RunName != runName {
		t.Fatalf("unexpected link: %+v", links[0])
	}
}

func TestWriteStoreError_DistinguishesErrNoRowsFromDBErrors(t *testing.T) {
	recNotFound := httptest.NewRecorder()
	writeStoreError(recNotFound, fmt.Errorf("get job: %w", pgx.ErrNoRows), "job not found", "failed to load job")
	if recNotFound.Code != http.StatusNotFound {
		t.Fatalf("ErrNoRows status = %d, want 404", recNotFound.Code)
	}

	recDBErr := httptest.NewRecorder()
	writeStoreError(recDBErr, errors.New("connection reset by peer"), "job not found", "failed to load job")
	if recDBErr.Code != http.StatusInternalServerError {
		t.Fatalf("DB error status = %d, want 500", recDBErr.Code)
	}
}

func TestFetchWorkerMetrics_ChecksHTTPStatusAndScannerErrors(t *testing.T) {
	t.Run("200_ok_parses_prometheus_metrics", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte("# HELP rips_batches_processed\nrips_batches_processed 14\nrips_policies_processed 2500\n"))
		}))
		defer srv.Close()

		got, err := fetchWorkerMetrics(context.Background(), srv.Client(), srv.URL)
		if err != nil {
			t.Fatalf("fetchWorkerMetrics unexpected error: %v", err)
		}
		if got["rips_batches_processed"] != 14 || got["rips_policies_processed"] != 2500 {
			t.Fatalf("unexpected parsed metrics: %+v", got)
		}
	})

	t.Run("non_200_status_returns_error", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.WriteHeader(http.StatusServiceUnavailable)
			_, _ = w.Write([]byte("service unavailable"))
		}))
		defer srv.Close()

		if _, err := fetchWorkerMetrics(context.Background(), srv.Client(), srv.URL); err == nil {
			t.Fatalf("expected error on HTTP 503 metrics response")
		}
	})

	t.Run("scanner_error_propagates", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.WriteHeader(http.StatusOK)
			// Exceed bufio.MaxScanTokenSize (64 KiB) on a single line.
			_, _ = w.Write([]byte(strings.Repeat("x", 70*1024)))
		}))
		defer srv.Close()

		if _, err := fetchWorkerMetrics(context.Background(), srv.Client(), srv.URL); err == nil {
			t.Fatalf("expected scanner error on oversized metrics line")
		}
	})
}
