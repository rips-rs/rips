package worker

import (
	"log/slog"
	"strings"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// probeEngineBuild runs `rips-engine version --json` via engine.ProbeBuildInfo
// and returns the parsed BuildInfo. Best-effort: returns nil + a logged warning
// on any failure so rolling upgrades are never blocked.
func probeEngineBuild(engineBinary string) *jobs.EngineBuild {
	var info jobs.EngineBuild
	if err := engine.ProbeBuildInfo(engineBinary, &info); err != nil {
		slog.Warn("engine build-info probe failed", "binary", engineBinary, "error", err)
		return nil
	}

	dirty := ""
	if info.GitDirty {
		dirty = " (dirty)"
	}
	slog.Info("engine build-info: detected",
		"version", info.Version,
		"git", info.GitShort+dirty,
		"built", info.BuildTimestamp,
		"target", info.RustcTarget,
		"features", strings.Join(info.Features, ","),
	)
	return &info
}
