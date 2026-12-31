package web

import (
	"log/slog"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// probeServerEngineBuild runs `rips-engine version --json` via
// engine.ProbeBuildInfo for the verify-page drift check. Best-effort: returns
// nil + a logged warning on failure so server startup is never blocked.
func probeServerEngineBuild(engineBinary string) *catalog.EngineBuild {
	var info catalog.EngineBuild
	if err := engine.ProbeBuildInfo(engineBinary, &info); err != nil {
		slog.Warn("server engine build probe failed", "binary", engineBinary, "error", err)
		return nil
	}

	dirty := ""
	if info.GitDirty {
		dirty = " (dirty)"
	}
	slog.Info("server engine build: detected",
		"version", info.Version,
		"git", info.GitShort+dirty,
		"built", info.BuildTimestamp,
	)
	return &info
}
