// Package data provides the data bundle service for remote workers.
// It creates a tar.gz archive of a parent bundle root containing both
// `data/` (excluding `calculation_formulas/`) and `config/product_mappings.toml`,
// refreshing lazily when file modification times advance.
package data

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"os"
	"path"
	"path/filepath"
	"strings"
	"sync"

	"golang.org/x/sync/singleflight"
)

// NoBundleMarker prevents a restricted or mixed-access directory (either
// `dataDir` or its parent run root) from being archived and sent to workers.
const NoBundleMarker = ".rips-no-bundle"

// Bundler creates and caches a tar.gz archive of `data/` + `config/product_mappings.toml`.
type Bundler struct {
	dataDir   string
	configDir string

	mu         sync.RWMutex
	hash       string // "sha256:<hex>"
	archive    []byte // compressed tar.gz
	maxMtimeNs int64
	fileCount  int

	refreshGroup singleflight.Group
}

// NewBundler creates a Bundler for the given data directory, resolving the
// sibling `config/` directory at `<parent(dataDir)>/config`.
func NewBundler(dataDir string) *Bundler {
	cleanData := filepath.Clean(dataDir)
	configDir := filepath.Join(filepath.Dir(cleanData), "config")
	return &Bundler{
		dataDir:   cleanData,
		configDir: configDir,
	}
}

// NewBundlerWithConfig creates a Bundler with explicit data and config directories.
func NewBundlerWithConfig(dataDir, configDir string) *Bundler {
	return &Bundler{
		dataDir:   filepath.Clean(dataDir),
		configDir: filepath.Clean(configDir),
	}
}

// Refresh rebuilds the archive unconditionally outside the read lock.
// Returns true if the content hash changed. If archiving fails, any previously
// cached archive is cleared so stale or newly restricted data is never served.
func (b *Bundler) Refresh() (bool, error) {
	mappingsPath := filepath.Join(b.configDir, "product_mappings.toml")
	archive, hash, maxMtimeNs, fileCount, err := buildArchive(b.dataDir, mappingsPath)
	if err != nil {
		b.mu.Lock()
		b.archive = nil
		b.hash = ""
		b.maxMtimeNs = 0
		b.fileCount = 0
		b.mu.Unlock()
		return false, fmt.Errorf("build archive: %w", err)
	}

	b.mu.Lock()
	changed := b.hash != hash
	b.hash = hash
	b.archive = archive
	b.maxMtimeNs = maxMtimeNs
	b.fileCount = fileCount
	b.mu.Unlock()

	if changed {
		slog.Info("data bundle refreshed", "hash", hash, "size", len(archive), "files", fileCount)
	}
	return changed, nil
}

func (b *Bundler) ensureFresh() ([]byte, string) {
	// Coalesce concurrent refresh checks via singleflight and run all disk I/O
	// and gzip compression outside b.mu so readers are never blocked.
	_, _, _ = b.refreshGroup.Do("refresh", func() (any, error) {
		b.mu.RLock()
		curArch := b.archive
		curMtime, curCount := b.maxMtimeNs, b.fileCount
		b.mu.RUnlock()

		needsBuild := curArch == nil
		if !needsBuild {
			mappingsPath := filepath.Join(b.configDir, "product_mappings.toml")
			mtimeNs, count, err := scanBundleState(b.dataDir, mappingsPath)
			if err != nil {
				slog.Warn("failed to scan data bundle state", "data_dir", b.dataDir, "error", err)
				needsBuild = true
			} else if mtimeNs > curMtime || count != curCount {
				needsBuild = true
			}
		}

		if needsBuild {
			if _, err := b.Refresh(); err != nil {
				slog.Warn("lazy data bundle refresh failed", "error", err)
			}
		}
		return nil, nil
	})

	b.mu.RLock()
	arch, h := b.archive, b.hash
	b.mu.RUnlock()
	return arch, h
}

// Hash returns the current content hash (lazily refreshing if mtime advanced),
// or "" if not yet built.
func (b *Bundler) Hash() string {
	_, h := b.ensureFresh()
	return h
}

// Archive returns the current tar.gz bytes and hash, lazily rebuilding the
// bundle when the underlying `data/` or `config/product_mappings.toml` mtimes
// advance or file count changes.
func (b *Bundler) Archive() ([]byte, string) {
	return b.ensureFresh()
}

func checkBundleAllowed(dataDir string) error {
	for _, dir := range []string{dataDir, filepath.Dir(dataDir)} {
		marker := filepath.Join(dir, NoBundleMarker)
		_, err := os.Lstat(marker)
		if err == nil {
			return fmt.Errorf("refusing to bundle restricted data root %q: %s marker present", dataDir, NoBundleMarker)
		}
		if !os.IsNotExist(err) {
			return fmt.Errorf("check bundle marker %q: %w", marker, err)
		}
	}
	return nil
}

func isExcludedDataRel(relSlash string) bool {
	if relSlash == "calculation_formulas" || strings.HasPrefix(relSlash, "calculation_formulas/") {
		return true
	}
	for _, seg := range strings.Split(relSlash, "/") {
		if seg == ".git" || seg == ".env" || strings.HasPrefix(seg, ".env.") {
			return true
		}
	}
	return false
}

func scanBundleState(dataDir, mappingsPath string) (maxMtimeNs int64, fileCount int, err error) {
	if err := checkBundleAllowed(dataDir); err != nil {
		return 0, 0, err
	}
	err = filepath.WalkDir(dataDir, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		rel, relErr := filepath.Rel(dataDir, p)
		if relErr != nil {
			return relErr
		}
		relSlash := filepath.ToSlash(rel)
		if isExcludedDataRel(relSlash) {
			if d.IsDir() {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Type()&os.ModeSymlink != 0 {
			return fmt.Errorf("refusing to bundle symlink %q inside data root", p)
		}
		info, infoErr := d.Info()
		if infoErr != nil {
			return infoErr
		}
		if m := info.ModTime().UnixNano(); m > maxMtimeNs {
			maxMtimeNs = m
		}
		if !d.IsDir() {
			fileCount++
		}
		return nil
	})
	if err != nil {
		return 0, 0, err
	}

	if info, statErr := os.Lstat(mappingsPath); statErr == nil {
		if info.Mode()&os.ModeSymlink != 0 {
			return 0, 0, fmt.Errorf("refusing to bundle symlink %q inside data root", mappingsPath)
		}
		if !info.IsDir() {
			if m := info.ModTime().UnixNano(); m > maxMtimeNs {
				maxMtimeNs = m
			}
			fileCount++
		}
	} else if !os.IsNotExist(statErr) {
		return 0, 0, statErr
	}
	return maxMtimeNs, fileCount, nil
}

// buildArchive builds a tar.gz containing `data/...` (excluding
// `calculation_formulas/`, `.git/`, and `.env*`) and `config/product_mappings.toml` (when present).
// Streams tar bytes directly through gzip and sha256 in a single pass, avoiding
// buffering the uncompressed tar in RAM.
func buildArchive(dataDir, mappingsPath string) (gzBytes []byte, hash string, maxMtimeNs int64, fileCount int, err error) {
	if err := checkBundleAllowed(dataDir); err != nil {
		return nil, "", 0, 0, err
	}
	var gzBuf bytes.Buffer
	gzWriter := gzip.NewWriter(&gzBuf)
	hasher := sha256.New()
	tarWriter := tar.NewWriter(io.MultiWriter(gzWriter, hasher))

	writeEntry := func(fsPath string, info os.FileInfo, tarName string) error {
		if m := info.ModTime().UnixNano(); m > maxMtimeNs {
			maxMtimeNs = m
		}
		header, hErr := tar.FileInfoHeader(info, "")
		if hErr != nil {
			return hErr
		}
		header.Name = tarName
		if info.IsDir() && !strings.HasSuffix(header.Name, "/") {
			header.Name += "/"
		}
		if wErr := tarWriter.WriteHeader(header); wErr != nil {
			return wErr
		}
		if info.IsDir() {
			return nil
		}
		fileCount++
		f, oErr := os.Open(fsPath)
		if oErr != nil {
			return oErr
		}
		defer f.Close()
		_, cErr := io.Copy(tarWriter, f)
		return cErr
	}

	walkErr := filepath.Walk(dataDir, func(p string, info os.FileInfo, wErr error) error {
		if wErr != nil {
			return wErr
		}
		rel, relErr := filepath.Rel(dataDir, p)
		if relErr != nil {
			return relErr
		}
		relSlash := filepath.ToSlash(rel)
		if isExcludedDataRel(relSlash) {
			if info.IsDir() {
				return filepath.SkipDir
			}
			return nil
		}
		if info.Mode()&os.ModeSymlink != 0 {
			return fmt.Errorf("refusing to bundle symlink %q inside data root", p)
		}
		tarName := "data"
		if relSlash != "." {
			tarName = path.Join("data", relSlash)
		}
		return writeEntry(p, info, tarName)
	})
	if walkErr != nil {
		return nil, "", 0, 0, fmt.Errorf("walk data dir: %w", walkErr)
	}

	if info, statErr := os.Lstat(mappingsPath); statErr == nil {
		if info.Mode()&os.ModeSymlink != 0 {
			return nil, "", 0, 0, fmt.Errorf("refusing to bundle symlink %q inside data root", mappingsPath)
		}
		if !info.IsDir() {
			if dirInfo, dErr := os.Stat(filepath.Dir(mappingsPath)); dErr == nil && dirInfo.IsDir() {
				if err := writeEntry(filepath.Dir(mappingsPath), dirInfo, "config"); err != nil {
					return nil, "", 0, 0, fmt.Errorf("write config dir header: %w", err)
				}
			}
			if err := writeEntry(mappingsPath, info, "config/product_mappings.toml"); err != nil {
				return nil, "", 0, 0, fmt.Errorf("write product_mappings.toml: %w", err)
			}
		}
	} else if !os.IsNotExist(statErr) {
		return nil, "", 0, 0, statErr
	}

	if err := tarWriter.Close(); err != nil {
		return nil, "", 0, 0, fmt.Errorf("close tar: %w", err)
	}
	if err := gzWriter.Close(); err != nil {
		return nil, "", 0, 0, fmt.Errorf("gzip close: %w", err)
	}

	hash = fmt.Sprintf("sha256:%x", hasher.Sum(nil))
	return gzBuf.Bytes(), hash, maxMtimeNs, fileCount, nil
}
