package catalog

import (
	"crypto/sha256"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"sync"
)

type fileHashEntry struct {
	size    int64
	modNano int64
	hash    string
}

// DirectoryHashCache memoizes SHA-256 file digests keyed by slash-normalized
// relative path and invalidated whenever a file's size or mtime changes. The
// zero value is ready to use.
type DirectoryHashCache struct {
	mu         sync.Mutex
	entries    map[string]fileHashEntry
	hashFileFn func(string) (string, error) // optional override for testing; defaults to HashFile
}

// SetHashFileFunc overrides the underlying file-hashing function (used in tests
// to count actual disk reads).
func (c *DirectoryHashCache) SetHashFileFunc(fn func(string) (string, error)) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.hashFileFn = fn
}

// SeedFromCatalog populates cache entries from an existing catalog FileHashes
// map using os.Stat metadata only (zero file reads).
func (c *DirectoryHashCache) SeedFromCatalog(baseDir string, fileHashes map[string]string) {
	if baseDir == "" || len(fileHashes) == 0 {
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.entries == nil {
		c.entries = make(map[string]fileHashEntry, len(fileHashes))
	}
	for rel, hash := range fileHashes {
		if hash == "" {
			continue
		}
		normRel := filepath.ToSlash(rel)
		info, err := os.Stat(filepath.Join(baseDir, filepath.FromSlash(normRel)))
		if err != nil || info.IsDir() {
			continue
		}
		c.entries[normRel] = fileHashEntry{
			size:    info.Size(),
			modNano: info.ModTime().UnixNano(),
			hash:    hash,
		}
	}
}

// HashDirectory returns SHA-256 hashes for all files under baseDir, reusing
// cached digests for files whose size and modification timestamp have not
// changed. Walks the filesystem and computes hashes outside the mutex so
// concurrent callers are not serialized behind disk I/O.
func (c *DirectoryHashCache) HashDirectory(baseDir string) (map[string]string, error) {
	c.mu.Lock()
	snapshot := make(map[string]fileHashEntry, len(c.entries))
	for k, v := range c.entries {
		snapshot[k] = v
	}
	hashFn := c.hashFileFn
	c.mu.Unlock()
	if hashFn == nil {
		hashFn = HashFile
	}

	hashes := make(map[string]string, len(snapshot))
	updated := make(map[string]fileHashEntry, len(snapshot))
	err := filepath.WalkDir(baseDir, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			return nil
		}
		rel, err := filepath.Rel(baseDir, path)
		if err != nil {
			return err
		}
		rel = filepath.ToSlash(rel)

		info, err := d.Info()
		if err != nil {
			return fmt.Errorf("stat %s: %w", rel, err)
		}
		size := info.Size()
		modNano := info.ModTime().UnixNano()
		if cached, ok := snapshot[rel]; ok && cached.size == size && cached.modNano == modNano && cached.hash != "" {
			hashes[rel] = cached.hash
			updated[rel] = cached
			return nil
		}

		hash, err := hashFn(path)
		if err != nil {
			return fmt.Errorf("hash %s: %w", rel, err)
		}
		updated[rel] = fileHashEntry{
			size:    size,
			modNano: modNano,
			hash:    hash,
		}
		hashes[rel] = hash
		return nil
	})
	if err != nil {
		return hashes, err
	}

	c.mu.Lock()
	c.entries = updated
	c.mu.Unlock()
	return hashes, nil
}

// HashDirectory computes SHA-256 hashes for all files under baseDir,
// returning a map of relative path → hex hash. Matches the Rust
// actuarial_math::common::manifest::hash_directory output.
func HashDirectory(baseDir string) (map[string]string, error) {
	hashes := make(map[string]string)

	err := filepath.WalkDir(baseDir, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			return nil
		}
		rel, err := filepath.Rel(baseDir, path)
		if err != nil {
			return err
		}
		// Normalize to forward slashes for cross-platform consistency
		rel = filepath.ToSlash(rel)

		hash, err := HashFile(path)
		if err != nil {
			return fmt.Errorf("hash %s: %w", rel, err)
		}
		hashes[rel] = hash
		return nil
	})

	return hashes, err
}

// HashFile computes the SHA-256 hex digest of a single file by streaming into
// the hasher without loading the entire file into memory.
func HashFile(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return fmt.Sprintf("%x", h.Sum(nil)), nil
}

// CompareHashes compares run manifest hashes against current file hashes,
// returning a slice of comparison entries sorted by category and name.
func CompareHashes(
	runProductHashes, runAssumptionHashes, runRateTableHashes, runLineageFingerprints map[string]string,
	currentFileHashes map[string]string,
	catalogLineages []Lineage,
	catalogBundles []BundleView,
) []HashComparison {
	var comparisons []HashComparison

	// Products
	for name, runHash := range runProductHashes {
		currentHash := currentFileHashes[name]
		comparisons = append(comparisons, HashComparison{
			Category:    "Product",
			Name:        name,
			RunHash:     runHash,
			CurrentHash: currentHash,
			Match:       runHash == currentHash,
		})
	}

	// Assumptions — Step 6: run manifests key assumption_hashes by bundle_id;
	// the current hash is the bundle file's hash from the inspect `bundles`
	// slice (keyed by BundleID). Pre-Step-6 runs keyed by valuation_group do
	// not resolve to a bundle id → NotComparable (a neutral state, not a
	// scary false mismatch).
	bundleHashByID := make(map[string]string, len(catalogBundles))
	for _, b := range catalogBundles {
		bundleHashByID[b.BundleID] = b.FileHash
	}
	for name, runHash := range runAssumptionHashes {
		currentHash, ok := bundleHashByID[name]
		comparisons = append(comparisons, HashComparison{
			Category:      "Assumption",
			Name:          name,
			RunHash:       runHash,
			CurrentHash:   currentHash,
			Match:         ok && runHash == currentHash,
			NotComparable: !ok,
		})
	}

	// Rate tables
	for name, runHash := range runRateTableHashes {
		currentHash := currentFileHashes[name]
		comparisons = append(comparisons, HashComparison{
			Category:    "Rate Table",
			Name:        name,
			RunHash:     runHash,
			CurrentHash: currentHash,
			Match:       runHash == currentHash,
		})
	}

	// Lineage fingerprints (compare against catalog lineages)
	lineageMap := make(map[string]string)
	for _, l := range catalogLineages {
		key := l.Group + ":" + l.Basis
		lineageMap[key] = l.FinalFingerprint
	}
	for name, runHash := range runLineageFingerprints {
		// Step 6: catalog lineages are now keyed product_id:basis. A
		// pre-Step-6 run keyed valuation_group:basis won't be present →
		// NotComparable rather than a false mismatch.
		currentHash, ok := lineageMap[name]
		comparisons = append(comparisons, HashComparison{
			Category:      "Lineage",
			Name:          name,
			RunHash:       runHash,
			CurrentHash:   currentHash,
			Match:         ok && runHash == currentHash,
			NotComparable: !ok,
		})
	}

	sort.Slice(comparisons, func(i, j int) bool {
		if comparisons[i].Category != comparisons[j].Category {
			return comparisons[i].Category < comparisons[j].Category
		}
		return comparisons[i].Name < comparisons[j].Name
	})

	return comparisons
}

// HashComparison is one row in the verification table.
type HashComparison struct {
	Category    string
	Name        string
	RunHash     string
	CurrentHash string
	Match       bool
	// NotComparable is true when the run's key has no counterpart in the
	// current catalog under the Step 6 key scheme (e.g. a pre-Step-6 run
	// whose assumption_hashes are keyed by valuation_group / whose lineage
	// fingerprints are keyed valuation_group:basis). Such rows are neither
	// a match nor a tamper signal — the verify page renders them neutrally.
	NotComparable bool
}
