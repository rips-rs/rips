package data

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"io"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func readTarNames(t *testing.T, gzData []byte) map[string]string {
	t.Helper()
	zr, err := gzip.NewReader(bytes.NewReader(gzData))
	if err != nil {
		t.Fatalf("gzip.NewReader: %v", err)
	}
	defer zr.Close()

	tr := tar.NewReader(zr)
	out := make(map[string]string)
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			t.Fatalf("tar.Next: %v", err)
		}
		if hdr.Typeflag == tar.TypeReg {
			b, _ := io.ReadAll(tr)
			out[hdr.Name] = string(b)
		}
	}
	return out
}

func TestBundler_ParentRootExcludesFormulasIncludesProductMappingsAndLazyRefreshes(t *testing.T) {
	root := t.TempDir()
	dataDir := filepath.Join(root, "data")
	configDir := filepath.Join(root, "config")

	if err := os.MkdirAll(filepath.Join(dataDir, "products"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(dataDir, "calculation_formulas", "sha1"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(configDir, 0o755); err != nil {
		t.Fatal(err)
	}

	prodPath := filepath.Join(dataDir, "products", "ul_standard.toml")
	if err := os.WriteFile(prodPath, []byte("name = 'v1'\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "calculation_formulas", "sha1", "catalog.toml"), []byte("[[entry]]\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	mappingsPath := filepath.Join(configDir, "product_mappings.toml")
	if err := os.WriteFile(mappingsPath, []byte("[defaults]\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	bundler := NewBundler(dataDir)
	if _, err := bundler.Refresh(); err != nil {
		t.Fatalf("Refresh: %v", err)
	}

	arch1, hash1 := bundler.Archive()
	if arch1 == nil || hash1 == "" {
		t.Fatal("expected initial archive and hash")
	}

	files1 := readTarNames(t, arch1)
	if files1["data/products/ul_standard.toml"] != "name = 'v1'\n" {
		t.Errorf("missing or wrong data/products/ul_standard.toml: %v", files1)
	}
	if files1["config/product_mappings.toml"] != "[defaults]\n" {
		t.Errorf("missing config/product_mappings.toml: %v", files1)
	}
	for k := range files1 {
		if filepath.Base(filepath.Dir(k)) == "sha1" || k == "data/calculation_formulas/sha1/catalog.toml" {
			t.Errorf("calculation_formulas must be excluded from worker bundle, found %q", k)
		}
	}

	// Advance mtime on config/product_mappings.toml and verify Archive() lazily refreshes ETag hash.
	if err := os.WriteFile(mappingsPath, []byte("[defaults]\n# updated\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	future := time.Now().Add(2 * time.Second)
	if err := os.Chtimes(mappingsPath, future, future); err != nil {
		t.Fatal(err)
	}

	arch2, hash2 := bundler.Archive()
	if hash2 == hash1 {
		t.Fatalf("expected lazy refresh to produce new ETag hash after mtime advance, still %s", hash2)
	}
	files2 := readTarNames(t, arch2)
	if files2["config/product_mappings.toml"] != "[defaults]\n# updated\n" {
		t.Errorf("expected updated product_mappings.toml in refreshed archive, got %q", files2["config/product_mappings.toml"])
	}
}

func TestBundler_RefusesNoBundleMarkerInDataDirAndClearsCache(t *testing.T) {
	root := t.TempDir()
	dataDir := filepath.Join(root, "data")
	if err := os.MkdirAll(filepath.Join(dataDir, "products"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "products", "sample.toml"), []byte("name = 'ok'\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	bundler := NewBundler(dataDir)
	if _, err := bundler.Refresh(); err != nil {
		t.Fatalf("expected initial Refresh to succeed: %v", err)
	}
	if arch, h := bundler.Archive(); arch == nil || h == "" {
		t.Fatal("expected initial archive to be cached")
	}

	if err := os.WriteFile(filepath.Join(dataDir, NoBundleMarker), []byte("restricted\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	if _, err := bundler.Refresh(); err == nil {
		t.Fatal("expected Refresh to fail when .rips-no-bundle exists in dataDir")
	}
	if arch, h := bundler.Archive(); arch != nil || h != "" {
		t.Fatalf("expected stale cache to be cleared after marker added, got hash=%q len=%d", h, len(arch))
	}
}

func TestBundler_RefusesNoBundleMarkerInParentRoot(t *testing.T) {
	root := t.TempDir()
	dataDir := filepath.Join(root, "data")
	if err := os.MkdirAll(filepath.Join(dataDir, "products"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "products", "sample.toml"), []byte("name = 'ok'\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	bundler := NewBundler(dataDir)
	if _, err := bundler.Refresh(); err != nil {
		t.Fatalf("expected initial Refresh to succeed: %v", err)
	}

	if err := os.WriteFile(filepath.Join(root, NoBundleMarker), []byte("restricted\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	if arch, h := bundler.Archive(); arch != nil || h != "" {
		t.Fatalf("expected Archive() to rescan, fail, and clear cache for parent marker, got hash=%q len=%d", h, len(arch))
	}
	if _, err := bundler.Refresh(); err == nil {
		t.Fatal("expected Refresh to fail when .rips-no-bundle exists in parent run root")
	}
}

func TestBundler_RefusesSymlinkInsideDataDir(t *testing.T) {
	root := t.TempDir()
	outside := t.TempDir()
	secretPath := filepath.Join(outside, "secret.csv")
	if err := os.WriteFile(secretPath, []byte("secret\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	dataDir := filepath.Join(root, "data")
	if err := os.MkdirAll(dataDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(secretPath, filepath.Join(dataDir, "leak.csv")); err != nil {
		t.Fatal(err)
	}

	bundler := NewBundler(dataDir)
	if _, err := bundler.Refresh(); err == nil {
		t.Fatal("expected Refresh to refuse symlink inside dataDir")
	}
	if arch, h := bundler.Archive(); arch != nil || h != "" {
		t.Fatalf("expected nil archive for symlinked data root, got hash=%q", h)
	}
}

func TestBundler_ExcludesGitAndEnvFiles(t *testing.T) {
	root := t.TempDir()
	dataDir := filepath.Join(root, "data")
	if err := os.MkdirAll(filepath.Join(dataDir, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(dataDir, "sub"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "ok.toml"), []byte("ok = true\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, ".git", "config"), []byte("[core]\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, ".env"), []byte("SECRET=1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "sub", ".env.local"), []byte("SECRET=2\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	bundler := NewBundler(dataDir)
	if _, err := bundler.Refresh(); err != nil {
		t.Fatalf("Refresh: %v", err)
	}
	arch, _ := bundler.Archive()
	files := readTarNames(t, arch)
	if files["data/ok.toml"] != "ok = true\n" {
		t.Fatalf("expected data/ok.toml in archive, got %v", files)
	}
	for k := range files {
		if k == "data/.git/config" || k == "data/.env" || k == "data/sub/.env.local" {
			t.Errorf("sensitive metadata file %q must be excluded from worker bundle", k)
		}
	}
}
