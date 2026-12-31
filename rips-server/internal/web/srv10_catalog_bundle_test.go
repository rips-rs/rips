package web

import (
	"context"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/data"
)

func TestRefreshCatalogSingleflightAndInvalidation(t *testing.T) {
	var loadCalls atomic.Int32
	gate := make(chan struct{})

	p := &pageHandlers{
		loadCatalogFn: func(ctx context.Context, engineBinary, dataDir, outputDir string) (*catalog.InspectCatalog, error) {
			n := loadCalls.Add(1)
			if n == 1 {
				<-gate
			}
			return &catalog.InspectCatalog{
				Runs: []catalog.Run{{RunID: "run-1", RunName: "First"}},
			}, nil
		},
	}

	const callers = 20
	var wg sync.WaitGroup
	wg.Add(callers)
	for i := 0; i < callers; i++ {
		go func() {
			defer wg.Done()
			p.refreshCatalog(context.Background())
		}()
	}

	// Give goroutines time to enter singleflight before releasing gate.
	time.Sleep(25 * time.Millisecond)
	close(gate)
	wg.Wait()

	if got := loadCalls.Load(); got != 1 {
		t.Fatalf("expected 20 concurrent refreshCatalog calls to coalesce into 1 load, got %d", got)
	}

	// Immediate follow-up within TTL must skip reload.
	p.refreshCatalog(context.Background())
	if got := loadCalls.Load(); got != 1 {
		t.Fatalf("expected TTL hit to skip reload, got %d loads", got)
	}

	// InvalidateCatalog (invoked on job completion / prune) forces immediate reload.
	p.InvalidateCatalog()
	p.refreshCatalog(context.Background())
	if got := loadCalls.Load(); got != 2 {
		t.Fatalf("expected InvalidateCatalog + refreshCatalog to reload once, got %d loads", got)
	}
}

func TestRunDetailRefreshesOnceOnFindRunMiss(t *testing.T) {
	const newRunID = "11111111-2222-3333-4444-555555555555"
	var loadCalls atomic.Int32

	p := &pageHandlers{
		outputDir: t.TempDir(),
		loadCatalogFn: func(ctx context.Context, engineBinary, dataDir, outputDir string) (*catalog.InspectCatalog, error) {
			loadCalls.Add(1)
			return &catalog.InspectCatalog{
				Runs: []catalog.Run{
					{
						RunID:   newRunID,
						RunName: "Just Completed Run",
					},
				},
			}, nil
		},
	}
	// Seed stale initial catalog without newRunID and mark it freshly loaded.
	p.catalog.Store(&catalog.InspectCatalog{})
	p.catalogRefreshedAt.Store(time.Now().UnixNano())

	r := chi.NewRouter()
	r.Get("/runs/{id}", p.runDetail)

	req := httptest.NewRequest(http.MethodGet, "/runs/"+newRunID, nil)
	rec := httptest.NewRecorder()
	r.ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200 after findRun miss refresh, got %d: %s", rec.Code, rec.Body.String())
	}
	if !strings.Contains(rec.Body.String(), "Just Completed Run") {
		t.Fatalf("expected rendered run_detail page to include new run name")
	}
	if got := loadCalls.Load(); got != 1 {
		t.Fatalf("expected exactly 1 catalog reload on miss, got %d", got)
	}

	// Missing run refreshes once and returns 404.
	reqMissing := httptest.NewRequest(http.MethodGet, "/runs/99999999-9999-9999-9999-999999999999", nil)
	recMissing := httptest.NewRecorder()
	r.ServeHTTP(recMissing, reqMissing)
	if recMissing.Code != http.StatusNotFound {
		t.Fatalf("expected HTTP 404 for nonexistent run, got %d", recMissing.Code)
	}
	if got := loadCalls.Load(); got != 2 {
		t.Fatalf("expected exactly 1 reload on nonexistent run miss, got %d total loads", got)
	}

	// Subsequent 404 requests within catalogRefreshTTL must NOT trigger another
	// catalog subprocess reload (prevents 404 subprocess storms).
	for _, bogusID := range []string{
		"99999999-9999-9999-9999-999999999999",
		"88888888-8888-8888-8888-888888888888",
	} {
		reqAgain := httptest.NewRequest(http.MethodGet, "/runs/"+bogusID, nil)
		recAgain := httptest.NewRecorder()
		r.ServeHTTP(recAgain, reqAgain)
		if recAgain.Code != http.StatusNotFound {
			t.Fatalf("expected HTTP 404 for %s, got %d", bogusID, recAgain.Code)
		}
	}
	if got := loadCalls.Load(); got != 2 {
		t.Fatalf("expected repeated 404s within TTL to skip reload, got %d total loads", got)
	}

	// Explicit invalidation (job completion / prune) clears the miss cooldown.
	p.InvalidateCatalog()
	reqAfterInv := httptest.NewRequest(http.MethodGet, "/runs/77777777-7777-7777-7777-777777777777", nil)
	recAfterInv := httptest.NewRecorder()
	r.ServeHTTP(recAfterInv, reqAfterInv)
	if recAfterInv.Code != http.StatusNotFound {
		t.Fatalf("expected HTTP 404 after invalidation, got %d", recAfterInv.Code)
	}
	if got := loadCalls.Load(); got != 3 {
		t.Fatalf("expected reload after InvalidateCatalog, got %d total loads", got)
	}
}

func TestRunVerifyReusesCachedDirectoryHashes(t *testing.T) {
	dataDir := t.TempDir()
	prodDir := filepath.Join(dataDir, "products")
	tblDir := filepath.Join(dataDir, "tables")
	if err := os.MkdirAll(prodDir, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(tblDir, 0755); err != nil {
		t.Fatal(err)
	}

	prodPath := filepath.Join(prodDir, "ul.toml")
	tblPath := filepath.Join(tblDir, "mort.csv")
	if err := os.WriteFile(prodPath, []byte("product = 'UL'\n"), 0644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(tblPath, []byte("age,rate\n35,0.001\n"), 0644); err != nil {
		t.Fatal(err)
	}

	prodHash, err := catalog.HashFile(prodPath)
	if err != nil {
		t.Fatal(err)
	}
	tblHash, err := catalog.HashFile(tblPath)
	if err != nil {
		t.Fatal(err)
	}

	const runID = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
	initialCat := &catalog.InspectCatalog{
		FileHashes: map[string]string{
			"products/ul.toml": prodHash,
			"tables/mort.csv":  tblHash,
		},
		Runs: []catalog.Run{
			{
				RunID:           runID,
				RunName:         "Verify Run",
				ProductHashes:   map[string]string{"products/ul.toml": prodHash},
				RateTableHashes: map[string]string{"tables/mort.csv": tblHash},
			},
		},
	}

	p := &pageHandlers{dataDir: dataDir}
	p.catalog.Store(initialCat)
	p.catalogRefreshedAt.Store(time.Now().UnixNano())
	p.hashCache.SeedFromCatalog(dataDir, initialCat.FileHashes)

	var diskHashReads atomic.Int32
	p.hashCache.SetHashFileFunc(func(path string) (string, error) {
		diskHashReads.Add(1)
		return catalog.HashFile(path)
	})

	r := chi.NewRouter()
	r.Get("/runs/{id}/verify", p.runVerify)

	// Request 1 & 2 with unchanged files: 0 disk reads thanks to seeded cache.
	for i := 0; i < 2; i++ {
		rec := httptest.NewRecorder()
		r.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/runs/"+runID+"/verify", nil))
		if rec.Code != http.StatusOK {
			t.Fatalf("verify request %d failed: %d", i+1, rec.Code)
		}
	}
	if got := diskHashReads.Load(); got != 0 {
		t.Fatalf("expected 0 disk HashFile reads on unchanged seeded dataDir, got %d", got)
	}

	// Modify only products/ul.toml (advance mtime + content): only 1 file should be re-hashed.
	if err := os.WriteFile(prodPath, []byte("product = 'UL_MODIFIED'\n"), 0644); err != nil {
		t.Fatal(err)
	}
	future := time.Now().Add(2 * time.Second)
	if err := os.Chtimes(prodPath, future, future); err != nil {
		t.Fatal(err)
	}

	rec := httptest.NewRecorder()
	r.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/runs/"+runID+"/verify", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("verify request after edit failed: %d", rec.Code)
	}
	if got := diskHashReads.Load(); got != 1 {
		t.Fatalf("expected only modified file (1) to be re-hashed, got %d reads", got)
	}
}

func TestServeDataBundleETagRefreshesOnConfigMtimeAdvance(t *testing.T) {
	root := t.TempDir()
	dataDir := filepath.Join(root, "data")
	cfgDir := filepath.Join(root, "config")
	if err := os.MkdirAll(filepath.Join(dataDir, "products"), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(cfgDir, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "products", "ul.toml"), []byte("name = 'UL'\n"), 0644); err != nil {
		t.Fatal(err)
	}
	mappingsPath := filepath.Join(cfgDir, "product_mappings.toml")
	if err := os.WriteFile(mappingsPath, []byte("[defaults]\n"), 0644); err != nil {
		t.Fatal(err)
	}

	bundler := data.NewBundler(dataDir)
	if _, err := bundler.Refresh(); err != nil {
		t.Fatalf("Bundler.Refresh: %v", err)
	}

	router := NewRouter(RouterConfig{
		Bundler:        bundler,
		InternalAPIKey: "secret-key",
	})

	getBundle := func(ifNoneMatch string) *httptest.ResponseRecorder {
		req := httptest.NewRequest(http.MethodGet, "/api/internal/data-bundle", nil)
		req.Header.Set("Authorization", "Bearer secret-key")
		if ifNoneMatch != "" {
			req.Header.Set("If-None-Match", ifNoneMatch)
		}
		rec := httptest.NewRecorder()
		router.ServeHTTP(rec, req)
		return rec
	}

	rec1 := getBundle("")
	if rec1.Code != http.StatusOK {
		t.Fatalf("expected 200 on initial bundle fetch, got %d", rec1.Code)
	}
	etag1 := rec1.Header().Get("ETag")
	if etag1 == "" {
		t.Fatal("expected non-empty ETag header")
	}

	// Matching If-None-Match returns 304 Not Modified.
	rec304 := getBundle(etag1)
	if rec304.Code != http.StatusNotModified {
		t.Fatalf("expected 304 when bundle unchanged, got %d", rec304.Code)
	}

	// Update config/product_mappings.toml and advance mtime: GET /api/internal/data-bundle
	// must lazily rebuild the bundle and return 200 with a new ETag.
	if err := os.WriteFile(mappingsPath, []byte("[defaults]\nupdated = true\n"), 0644); err != nil {
		t.Fatal(err)
	}
	future := time.Now().Add(3 * time.Second)
	if err := os.Chtimes(mappingsPath, future, future); err != nil {
		t.Fatal(err)
	}

	rec2 := getBundle(etag1)
	if rec2.Code != http.StatusOK {
		t.Fatalf("expected 200 after config/product_mappings.toml mtime advanced, got %d", rec2.Code)
	}
	etag2 := rec2.Header().Get("ETag")
	if etag2 == "" || etag2 == etag1 {
		t.Fatalf("expected updated ETag after config modification, got %q (was %q)", etag2, etag1)
	}
}
