package worker

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/data"
)

func TestDataCache_ExtractsParentRootAndResolvesProductMappingsFromDataDir(t *testing.T) {
	srcRoot := t.TempDir()
	srcData := filepath.Join(srcRoot, "data")
	srcConfig := filepath.Join(srcRoot, "config")
	if err := os.MkdirAll(filepath.Join(srcData, "products"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(srcConfig, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(srcData, "products", "ul_standard.toml"), []byte("id = 'ul'\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(srcConfig, "product_mappings.toml"), []byte("[products.WL_LIFE]\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	bundler := data.NewBundler(srcData)
	archive, hash := bundler.Archive()
	if archive == nil {
		t.Fatal("expected non-nil bundle archive")
	}

	cacheRoot := t.TempDir()
	dc := NewDataCache(cacheRoot)
	dataDir, err := dc.Update(archive, hash)
	if err != nil {
		t.Fatalf("DataCache.Update: %v", err)
	}

	if filepath.Base(dataDir) != "data" {
		t.Fatalf("DataDir() = %q, want trailing /data", dataDir)
	}

	// Verify "../config/product_mappings.toml" joined onto dataDir resolves cleanly!
	resolvedMappings := filepath.Join(dataDir, "..", "config", "product_mappings.toml")
	raw, err := os.ReadFile(resolvedMappings)
	if err != nil {
		t.Fatalf("read ../config/product_mappings.toml from dataDir: %v", err)
	}
	if string(raw) != "[products.WL_LIFE]\n" {
		t.Errorf("unexpected product_mappings.toml content: %q", string(raw))
	}

	// Verify updating to a second hash removes the entire previous extractRoot (both data/ and config/).
	oldExtractRoot := filepath.Dir(dataDir)
	if _, err := dc.Update(archive, "sha256:secondhash"); err != nil {
		t.Fatalf("second DataCache.Update: %v", err)
	}
	if _, err := os.Stat(oldExtractRoot); !os.IsNotExist(err) {
		t.Errorf("expected previous extractRoot %s to be cleaned up", oldExtractRoot)
	}
}
