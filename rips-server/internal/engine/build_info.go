package engine

import (
	"context"
	"encoding/json"
	"fmt"
	"os/exec"
	"strings"
	"time"
)

// ProbeBuildInfo runs `<engineBinary> version --json` with a 10s timeout and
// unmarshals the output into dst. Shared by both the server verify-page probe
// (internal/web) and remote worker startup registration (internal/worker).
func ProbeBuildInfo(engineBinary string, dst any) error {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	cmd := exec.CommandContext(ctx, engineBinary, "version", "--json")
	out, err := cmd.Output()
	if err != nil {
		return fmt.Errorf("run %s version --json: %w", engineBinary, err)
	}
	if err := json.Unmarshal(out, dst); err != nil {
		return fmt.Errorf("parse version json (%q): %w", strings.TrimSpace(string(out)), err)
	}
	return nil
}
