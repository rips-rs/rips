package web

import (
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/uuid"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// ─── Template rendering ───────────────────────────────────────────────────────

// TestJobNewExecutesWithProjectionAssumptions verifies that the new-run form
// renders without error when ProjectionAssumptionFiles is populated, covering
// the {{range .ProjectionAssumptionFiles}} block in the partial.
func TestJobNewExecutesWithProjectionAssumptions(t *testing.T) {
	data := jobNewData{
		ProjectionAssumptionFiles: []string{"conservative.toml", "base.toml"},
	}
	if err := jobNewTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("jobNew template with assumption files: %v", err)
	}
}

// TestJobDetailExecutesWithProjectionAssumptions exercises the new
// {{if .ProjectionAssumptions}} block added to the header panel.
func TestJobDetailExecutesWithProjectionAssumptions(t *testing.T) {
	cases := []struct {
		name  string
		field string
	}{
		{"empty", ""},
		{"set", "projection-assumptions/conservative.toml"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			data := jobDetailData{
				Job: &jobs.Job{
					ID:     uuid.New(),
					Status: jobs.StatusCompleted,
					Owner:  "tester",
				},
				ProjectionAssumptions: tc.field,
			}
			if err := jobDetailTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
				t.Fatalf("jobDetail template (%s): %v", tc.name, err)
			}
		})
	}
}

// ─── Form handler path validation ────────────────────────────────────────────

// setupDataDir creates a minimal dataDir with a projection-assumptions
// subdirectory containing one .toml file. Returns the root path and
// the name of the file placed there.
func setupDataDir(t *testing.T) (string, string) {
	t.Helper()
	root := t.TempDir()
	dir := filepath.Join(root, "projection-assumptions")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("setup: mkdir: %v", err)
	}
	name := "conservative.toml"
	if err := os.WriteFile(filepath.Join(dir, name), []byte("[lapse_prevention]\n"), 0o644); err != nil {
		t.Fatalf("setup: write: %v", err)
	}
	return root, name
}

// TestParseBaseJobFormProjectionAssumptions exercises the projection_assumptions
// and numeric field parsing in parseBaseJobForm: valid files resolve to the
// engine-relative path; blank leaves the field empty; path-traversal, unknown
// filenames, and malformed numbers return explicit errors (no silent drops),
// and createJobForm HTML-escapes error messages.
func TestParseBaseJobFormProjectionAssumptions(t *testing.T) {
	dataDir, name := setupDataDir(t)

	t.Run("valid file accepted and path resolved", func(t *testing.T) {
		form := url.Values{
			"owner":                        {"tester"},
			"projection_date":              {"2025-12-31"},
			"projection_assumptions":       {name},
			"projection_months":            {"120"},
			"credit_spread_grading_months": {"60"},
		}
		req := httptest.NewRequest(http.MethodPost, "/jobs/new-set", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()

		got, err := parseBaseJobForm(req, dataDir)
		if err != nil {
			t.Fatalf("parseBaseJobForm unexpected error: %v", err)
		}
		want := filepath.Join("projection-assumptions", name)
		if got.ProjectionAssumptions != want {
			t.Errorf("ProjectionAssumptions = %q, want %q", got.ProjectionAssumptions, want)
		}
	})

	t.Run("blank selection leaves field empty", func(t *testing.T) {
		form := url.Values{
			"owner":                  {"tester"},
			"projection_date":        {"2025-12-31"},
			"projection_assumptions": {""},
		}
		req := httptest.NewRequest(http.MethodPost, "/jobs/new-set", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()

		got, err := parseBaseJobForm(req, dataDir)
		if err != nil {
			t.Fatalf("parseBaseJobForm unexpected error: %v", err)
		}
		if got.ProjectionAssumptions != "" {
			t.Errorf("expected empty, got %q", got.ProjectionAssumptions)
		}
	})

	t.Run("path traversal rejected loudly", func(t *testing.T) {
		form := url.Values{
			"owner":                  {"tester"},
			"projection_date":        {"2025-12-31"},
			"projection_assumptions": {"../etc/passwd"},
		}
		req := httptest.NewRequest(http.MethodPost, "/jobs/new-set", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()

		if _, err := parseBaseJobForm(req, dataDir); err == nil {
			t.Fatalf("expected error for path traversal projection_assumptions")
		}
	})

	t.Run("unknown filename rejected loudly", func(t *testing.T) {
		form := url.Values{
			"owner":                  {"tester"},
			"projection_date":        {"2025-12-31"},
			"projection_assumptions": {"ghost.toml"},
		}
		req := httptest.NewRequest(http.MethodPost, "/jobs/new-set", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()

		if _, err := parseBaseJobForm(req, dataDir); err == nil {
			t.Fatalf("expected error for unknown projection_assumptions filename")
		}
	})

	t.Run("malformed numeric fields rejected instead of silent fallback", func(t *testing.T) {
		badCases := []url.Values{
			{"projection_months": {"12abc"}},
			{"projection_months": {"0"}},
			{"credit_spread_grading_months": {"-1"}},
			{"mortality_multiplier": {"NaN"}},
			{"lapse_scale": {"1.5x"}},
		}
		for _, form := range badCases {
			req := httptest.NewRequest(http.MethodPost, "/jobs", strings.NewReader(form.Encode()))
			req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
			_ = req.ParseForm()
			if _, err := parseBaseJobForm(req, dataDir); err == nil {
				t.Errorf("expected error for malformed form %v", form)
			}
		}
	})

	t.Run("createJobForm HTML-escapes invalid projection_assumptions name", func(t *testing.T) {
		p := &pageHandlers{dataDir: dataDir}
		form := url.Values{
			"owner":                  {"tester"},
			"projection_date":        {"2025-12-31"},
			"contract_file":          {"contracts/a.csv"},
			"projection_assumptions": {"<script>alert(1)</script>"},
		}
		req := httptest.NewRequest(http.MethodPost, "/jobs", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		rec := httptest.NewRecorder()
		p.createJobForm(rec, req)
		if rec.Code != http.StatusBadRequest {
			t.Fatalf("status = %d, want 400", rec.Code)
		}
		body := rec.Body.String()
		if strings.Contains(body, "<script>") {
			t.Fatalf("createJobForm emitted unescaped HTML: %s", body)
		}
		if !strings.Contains(body, "&lt;script&gt;") {
			t.Fatalf("expected escaped script tag in error box, got: %s", body)
		}
	})
}
