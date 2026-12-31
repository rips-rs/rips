package worker

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"golang.org/x/sync/singleflight"
)

// DataCache manages a local cache of the server's parent bundle root
// (`<extract_root>/data` + `<extract_root>/config/product_mappings.toml`),
// returning `<extract_root>/data` as DataDir() so `rips-engine --data-dir`
// resolves `"../config/product_mappings.toml"` cleanly without touching
// `projection.rs`.
//
// Active jobs acquire a reference to the current extract root so concurrent
// updates never delete a directory still being read by an in-flight engine.
type DataCache struct {
	mu            sync.Mutex
	cacheDir      string
	hash          string // current cached hash
	extractRoot   string // path to extracted parent bundle root
	dataDir       string // path to `<extract_root>/data` passed to `--data-dir`
	refs          map[string]int
	pendingDelete map[string]struct{}
	fetchGroup    singleflight.Group
}

// NewDataCache creates a cache in the given directory.
func NewDataCache(cacheDir string) *DataCache {
	return &DataCache{
		cacheDir:      cacheDir,
		refs:          make(map[string]int),
		pendingDelete: make(map[string]struct{}),
	}
}

// Hash returns the currently cached content hash.
func (dc *DataCache) Hash() string {
	dc.mu.Lock()
	defer dc.mu.Unlock()
	return dc.hash
}

// DataDir returns `<extract_root>/data` (or "" if not yet cached).
func (dc *DataCache) DataDir() string {
	dc.mu.Lock()
	defer dc.mu.Unlock()
	return dc.dataDir
}

// Acquire pins the current extract root and returns its dataDir alongside a
// release function that must be called when the job finishes reading from it.
func (dc *DataCache) Acquire() (dataDir string, release func()) {
	dc.mu.Lock()
	defer dc.mu.Unlock()
	return dc.acquireLocked()
}

func (dc *DataCache) acquireLocked() (dataDir string, release func()) {
	if dc.extractRoot == "" {
		return dc.dataDir, func() {}
	}
	if dc.refs == nil {
		dc.refs = make(map[string]int)
	}
	root := dc.extractRoot
	dc.refs[root]++
	var once sync.Once
	return dc.dataDir, func() {
		once.Do(func() {
			dc.releaseRoot(root)
		})
	}
}

func (dc *DataCache) releaseRoot(root string) {
	var toDelete string
	dc.mu.Lock()
	if dc.refs != nil {
		dc.refs[root]--
		if dc.refs[root] <= 0 {
			delete(dc.refs, root)
			if _, pending := dc.pendingDelete[root]; pending {
				delete(dc.pendingDelete, root)
				toDelete = root
			}
		}
	}
	dc.mu.Unlock()
	if toDelete != "" {
		if err := os.RemoveAll(toDelete); err != nil {
			slog.Warn("failed to remove deferred old cache", "path", toDelete, "error", err)
		}
	}
}

// EnsureFromClient coalesces concurrent data-bundle checks via singleflight,
// streams any new archive directly into extraction without io.ReadAll, and
// returns a ref-counted dataDir plus a release func.
func (dc *DataCache) EnsureFromClient(client *Client) (string, func(), error) {
	_, err, _ := dc.fetchGroup.Do("bundle", func() (any, error) {
		currentHash := dc.Hash()
		_, fetchErr := client.FetchDataBundleStream(currentHash, func(r io.Reader, hash string) error {
			_, updErr := dc.UpdateFromReader(r, hash)
			return updErr
		})
		return nil, fetchErr
	})
	if err != nil {
		return "", nil, err
	}
	dir, release := dc.Acquire()
	return dir, release, nil
}

// Update stores and extracts a new data bundle into `<cacheDir>/<sanitizedHash>`
// and returns `<extract_root>/data` for `--data-dir`.
func (dc *DataCache) Update(tarGzData []byte, hash string) (string, error) {
	return dc.UpdateFromReader(bytes.NewReader(tarGzData), hash)
}

// UpdateFromReader streams a tar.gz archive from r into a fresh staging
// directory, swaps it into place, and defers deletion of any previous extract
// root that still has active job references.
func (dc *DataCache) UpdateFromReader(r io.Reader, hash string) (string, error) {
	extractRoot := filepath.Join(dc.cacheDir, sanitizeHash(hash))

	// Extract outside the lock into a unique temp directory under cacheDir when
	// replacing an existing directory so concurrent readers are never disturbed.
	if err := os.MkdirAll(dc.cacheDir, 0755); err != nil {
		return "", fmt.Errorf("create cache dir: %w", err)
	}
	stageDir, err := os.MkdirTemp(dc.cacheDir, ".stage-*")
	if err != nil {
		return "", fmt.Errorf("create stage dir: %w", err)
	}
	if err := extractTarGzReader(r, stageDir); err != nil {
		_ = os.RemoveAll(stageDir)
		return "", fmt.Errorf("extract tar.gz: %w", err)
	}

	var removeNow string
	dc.mu.Lock()
	finalRoot := extractRoot
	if dc.extractRoot == extractRoot || (dc.refs != nil && dc.refs[extractRoot] > 0) {
		// Keep a distinct path if extractRoot is currently pinned by a reader.
		finalRoot = stageDir
	} else {
		_ = os.RemoveAll(extractRoot)
		if renameErr := os.Rename(stageDir, extractRoot); renameErr != nil {
			// Fallback to keeping stageDir if rename failed.
			finalRoot = stageDir
		}
	}

	dataSubdir := filepath.Join(finalRoot, "data")
	resolvedDataDir := finalRoot
	if info, statErr := os.Stat(dataSubdir); statErr == nil && info.IsDir() {
		resolvedDataDir = dataSubdir
	}

	oldRoot := dc.extractRoot
	if oldRoot != "" && oldRoot != finalRoot {
		if dc.refs != nil && dc.refs[oldRoot] > 0 {
			if dc.pendingDelete == nil {
				dc.pendingDelete = make(map[string]struct{})
			}
			dc.pendingDelete[oldRoot] = struct{}{}
		} else {
			removeNow = oldRoot
		}
	}

	dc.hash = hash
	dc.extractRoot = finalRoot
	dc.dataDir = resolvedDataDir
	dc.mu.Unlock()

	if removeNow != "" {
		if err := os.RemoveAll(removeNow); err != nil {
			slog.Warn("failed to remove old cache", "path", removeNow, "error", err)
		}
	}

	slog.Info("data cache updated", "hash", hash, "extract_root", finalRoot, "data_dir", resolvedDataDir)
	return resolvedDataDir, nil
}

// sanitizeHash returns a filesystem-safe version of the hash.
func sanitizeHash(hash string) string {
	result := make([]byte, len(hash))
	for i, c := range hash {
		if c == ':' || c == '/' {
			result[i] = '_'
		} else {
			result[i] = byte(c)
		}
	}
	return string(result)
}

// extractTarGzReader streams a tar.gz archive from r into destDir.
func extractTarGzReader(r io.Reader, destDir string) error {
	gzReader, err := gzip.NewReader(r)
	if err != nil {
		return fmt.Errorf("open gzip: %w", err)
	}
	defer gzReader.Close()

	tarReader := tar.NewReader(gzReader)

	for {
		header, err := tarReader.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			return fmt.Errorf("read tar: %w", err)
		}

		target := filepath.Join(destDir, header.Name)

		// Prevent path traversal
		if !strings.HasPrefix(target, destDir+string(filepath.Separator)) && target != destDir {
			return fmt.Errorf("path traversal in tar: %s", header.Name)
		}

		switch header.Typeflag {
		case tar.TypeDir:
			if err := os.MkdirAll(target, 0755); err != nil {
				return fmt.Errorf("mkdir %s: %w", target, err)
			}

		case tar.TypeReg:
			if err := os.MkdirAll(filepath.Dir(target), 0755); err != nil {
				return fmt.Errorf("mkdir parent %s: %w", target, err)
			}
			f, err := os.Create(target)
			if err != nil {
				return fmt.Errorf("create %s: %w", target, err)
			}
			if _, err := io.Copy(f, tarReader); err != nil {
				f.Close()
				return fmt.Errorf("write %s: %w", target, err)
			}
			f.Close()
		}
	}

	return nil
}
