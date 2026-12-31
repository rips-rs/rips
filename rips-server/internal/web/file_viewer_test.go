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

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

// newFileViewerHandlers builds a pageHandlers with a temp data dir and a
// catalog allowlist containing the given relative paths. Each path is
// created as an empty file under dataDir so the on-disk read succeeds
// when the allowlist check passes.
func newFileViewerHandlers(t *testing.T, allowlist []string) (*pageHandlers, string) {
	t.Helper()
	dir := t.TempDir()
	for _, rel := range allowlist {
		full := filepath.Join(dir, rel)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatalf("mkdir: %v", err)
		}
		if err := os.WriteFile(full, []byte("# placeholder\n"), 0o644); err != nil {
			t.Fatalf("write: %v", err)
		}
	}
	hashes := make(map[string]string, len(allowlist))
	for _, rel := range allowlist {
		hashes[rel] = "deadbeef"
	}
	p := &pageHandlers{dataDir: dir}
	p.catalog.Store(&catalog.InspectCatalog{FileHashes: hashes})
	return p, dir
}

// TestCatalogFileView_Allowlist exercises the security-critical guard: the
// handler must reject any path not present in catalog.FileHashes and must
// resolve allowlisted paths under the configured data dir.
func TestCatalogFileView_Allowlist(t *testing.T) {
	allowed := []string{
		"products/foo.toml",
		"tables/mortality/2024_cso.csv",
		"valuation-methods/library.toml",
	}
	p, _ := newFileViewerHandlers(t, allowed)

	cases := []struct {
		name     string
		path     string
		wantCode int
	}{
		{"empty path", "", http.StatusBadRequest},
		{"allowed toml", "products/foo.toml", http.StatusOK},
		{"allowed csv", "tables/mortality/2024_cso.csv", http.StatusOK},
		{"allowed methods library", "valuation-methods/library.toml", http.StatusOK},
		{"unlisted relative path", "products/secret.toml", http.StatusNotFound},
		{"path traversal up", "../../etc/passwd", http.StatusNotFound},
		{"path traversal nested", "products/../../../etc/passwd", http.StatusNotFound},
		{"absolute path", "/etc/passwd", http.StatusNotFound},
		{"allowlist key with prefix slash mismatch", "/products/foo.toml", http.StatusNotFound},
		{"unrelated file", "Cargo.toml", http.StatusNotFound},
	}
	for _, tc := range cases {
		tc := tc
		t.Run(tc.name, func(t *testing.T) {
			u := "/catalog/file"
			if tc.path != "" {
				u += "?path=" + url.QueryEscape(tc.path)
			}
			req := httptest.NewRequest("GET", u, nil)
			rec := httptest.NewRecorder()
			p.catalogFileView(rec, req)
			if rec.Code != tc.wantCode {
				body, _ := io.ReadAll(rec.Result().Body)
				t.Fatalf("path=%q code=%d want=%d body=%q", tc.path, rec.Code, tc.wantCode, string(body))
			}
		})
	}
}

// TestCatalogFileRaw_Allowlist runs the same guard against the raw
// download endpoint. It shares the FileHashes lookup; the only structural
// difference is no inline parsing.
func TestCatalogFileRaw_Allowlist(t *testing.T) {
	allowed := []string{"products/foo.toml"}
	p, _ := newFileViewerHandlers(t, allowed)

	cases := []struct {
		name     string
		path     string
		wantCode int
	}{
		{"allowed", "products/foo.toml", http.StatusOK},
		{"unlisted", "products/other.toml", http.StatusNotFound},
		{"traversal", "../../etc/passwd", http.StatusNotFound},
		{"empty", "", http.StatusBadRequest},
	}
	for _, tc := range cases {
		tc := tc
		t.Run(tc.name, func(t *testing.T) {
			u := "/catalog/file/raw"
			if tc.path != "" {
				u += "?path=" + url.QueryEscape(tc.path)
			}
			req := httptest.NewRequest("GET", u, nil)
			rec := httptest.NewRecorder()
			p.catalogFileRaw(rec, req)
			if rec.Code != tc.wantCode {
				t.Fatalf("path=%q code=%d want=%d", tc.path, rec.Code, tc.wantCode)
			}
		})
	}
}

// TestCatalogFileView_TooLarge confirms the >1 MiB branch renders a
// metadata-only response without attempting to parse the file. Uses 2 MiB
// of zero bytes so we don't depend on real input.
func TestCatalogFileView_TooLarge(t *testing.T) {
	dir := t.TempDir()
	rel := "tables/huge.csv"
	full := filepath.Join(dir, rel)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if err := os.WriteFile(full, make([]byte, catalogFileLimit+1024), 0o644); err != nil {
		t.Fatalf("write: %v", err)
	}
	p := &pageHandlers{dataDir: dir}
	p.catalog.Store(&catalog.InspectCatalog{FileHashes: map[string]string{rel: "abc"}})

	req := httptest.NewRequest("GET", "/catalog/file?path="+url.QueryEscape(rel), nil)
	rec := httptest.NewRecorder()
	p.catalogFileView(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("code=%d want=200", rec.Code)
	}
	body, _ := io.ReadAll(rec.Result().Body)
	if !strings.Contains(string(body), "too large to display") {
		t.Errorf("expected oversized notice in body; got first 400 bytes: %q", string(body[:min(400, len(body))]))
	}
}

// TestCatalogFileView_CSVPreview exercises the CSV body path: a small file
// with 3 header columns and 2 data rows must round-trip into the table.
func TestCatalogFileView_CSVPreview(t *testing.T) {
	dir := t.TempDir()
	rel := "tables/sample.csv"
	full := filepath.Join(dir, rel)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	body := "age,male,female\n25,0.001,0.0008\n26,0.0012,0.0009\n"
	if err := os.WriteFile(full, []byte(body), 0o644); err != nil {
		t.Fatalf("write: %v", err)
	}
	p := &pageHandlers{dataDir: dir}
	p.catalog.Store(&catalog.InspectCatalog{FileHashes: map[string]string{rel: "h"}})

	req := httptest.NewRequest("GET", "/catalog/file?path="+url.QueryEscape(rel), nil)
	rec := httptest.NewRecorder()
	p.catalogFileView(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("code=%d", rec.Code)
	}
	got, _ := io.ReadAll(rec.Result().Body)
	want := []string{"age", "male", "female", "0.001", "0.0009"}
	for _, w := range want {
		if !strings.Contains(string(got), w) {
			t.Errorf("body missing %q", w)
		}
	}
}
