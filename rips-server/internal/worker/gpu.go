package worker

import (
	"context"
	"encoding/json"
	"log/slog"
	"os/exec"
	"strings"
	"time"
)

// probeGPU runs `rips-engine gpu-info` and returns a short display string
// like "Vulkan — NVIDIA GeForce RTX 4070", or nil if no GPU is available.
func probeGPU(engineBinary string) *string {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	cmd := exec.CommandContext(ctx, engineBinary, "gpu-info")
	cmd.Stderr = nil // suppress wgpu/EGL warnings on headless Linux
	out, err := cmd.Output()
	if err != nil {
		slog.Warn("gpu-info probe failed", "error", err)
		return nil
	}

	var result struct {
		GPU     bool   `json:"gpu"`
		Backend string `json:"backend"`
		Device  string `json:"device"`
	}
	if err := json.Unmarshal(out, &result); err != nil {
		slog.Warn("gpu-info parse failed", "output", strings.TrimSpace(string(out)), "error", err)
		return nil
	}

	if !result.GPU {
		slog.Info("gpu-info: no GPU available")
		return nil
	}

	info := result.Backend + " — " + result.Device
	slog.Info("gpu-info: detected", "device", info)
	return &info
}
