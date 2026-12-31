package catalog

import (
	"context"
	"encoding/json"
	"fmt"
	"os/exec"
	"time"
)

// LoadCatalog spawns rips-engine inspect and parses the JSON output into an
// InspectCatalog. Returns an error if the engine binary is not found, exits
// with a non-zero code, or produces invalid JSON.
func LoadCatalog(ctx context.Context, engineBinary, dataDir, outputDir string) (*InspectCatalog, error) {
	ctx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()

	cmd := exec.CommandContext(ctx, engineBinary, "inspect",
		"--data-dir", dataDir,
		"--output-dir", outputDir,
	)

	stdout, err := cmd.Output()
	if err != nil {
		if exitErr, ok := err.(*exec.ExitError); ok {
			return nil, fmt.Errorf("rips-engine inspect exited %d: %s",
				exitErr.ExitCode(), string(exitErr.Stderr))
		}
		return nil, fmt.Errorf("rips-engine inspect: %w", err)
	}

	var catalog InspectCatalog
	if err := json.Unmarshal(stdout, &catalog); err != nil {
		return nil, fmt.Errorf("parse inspect output: %w", err)
	}

	return &catalog, nil
}
