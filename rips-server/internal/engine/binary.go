package engine

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"time"
)

// FindCompiledBinary locates the rips-engine executable for contract tests and
// local tooling.
//
// Resolution order:
//  1. RIPS_ENGINE_BINARY, if set and non-empty (must exist and be a regular file).
//  2. The newest regular binary under {CARGO_TARGET_DIR, <repoRoot>/target}/{release,debug}/rips-engine(.exe).
//
// Returns an explicit error when no binary is found so contract tests fail
// loudly instead of silently skipping.
func FindCompiledBinary(repoRoot string) (string, error) {
	if envBin := strings.TrimSpace(os.Getenv("RIPS_ENGINE_BINARY")); envBin != "" {
		info, err := os.Stat(envBin)
		if err != nil {
			return "", fmt.Errorf("RIPS_ENGINE_BINARY=%q is not accessible: %w", envBin, err)
		}
		if !info.Mode().IsRegular() {
			return "", fmt.Errorf("RIPS_ENGINE_BINARY=%q is not a regular file", envBin)
		}
		return envBin, nil
	}

	binName := "rips-engine"
	if runtime.GOOS == "windows" {
		binName += ".exe"
	}

	var targetDirs []string
	if targetDir := strings.TrimSpace(os.Getenv("CARGO_TARGET_DIR")); targetDir != "" {
		targetDirs = append(targetDirs, targetDir)
	}
	if repoRoot != "" {
		repoTarget := filepath.Join(repoRoot, "target")
		if len(targetDirs) == 0 || filepath.Clean(targetDirs[0]) != filepath.Clean(repoTarget) {
			targetDirs = append(targetDirs, repoTarget)
		}
	}

	var candidates []string
	for _, dir := range targetDirs {
		for _, profile := range []string{"release", "debug"} {
			candidates = append(candidates, filepath.Join(dir, profile, binName))
		}
	}

	var best string
	var bestTime time.Time
	for _, c := range candidates {
		info, err := os.Stat(c)
		if err != nil || !info.Mode().IsRegular() {
			continue
		}
		if best == "" || info.ModTime().After(bestTime) {
			best = c
			bestTime = info.ModTime()
		}
	}
	if best == "" {
		return "", fmt.Errorf("no compiled %s binary found (checked %s; run `cargo build --bin rips-engine`)", binName, strings.Join(candidates, ", "))
	}
	return best, nil
}
