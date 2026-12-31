package jobs

import (
	"context"
	"fmt"
	"log/slog"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

const (
	// ReaperInterval is how often the reaper checks for stale workers.
	ReaperInterval = 30 * time.Second

	// HeartbeatTimeout is how long a worker can go without a heartbeat
	// before being marked offline.
	HeartbeatTimeout = 45 // seconds
)

type staleWorkerReaper interface {
	MarkStaleWorkers(ctx context.Context, timeoutSeconds int) (int64, []uuid.UUID, error)
}

// StartReaper launches a background goroutine that periodically marks stale
// workers as offline, fails their orphaned jobs, evicts those jobs from
// resultCache, and closes their SSE streams with a terminal "failed" event.
// errWriter is used to write system_errors rows for each stale-worker batch
// (REQ-021). Pass NewErrorWriter(nil) to disable error capture.
func StartReaper(ctx context.Context, store *Store, errWriter *ledger.ErrorWriter, resultCache *ResultCache, broker *sse.Broker) {
	go func() {
		ticker := time.NewTicker(ReaperInterval)
		defer ticker.Stop()

		for {
			select {
			case <-ctx.Done():
				slog.Info("reaper stopped")
				return
			case <-ticker.C:
				reapOnce(ctx, store, errWriter, resultCache, broker)
			}
		}
	}()
}

func reapOnce(ctx context.Context, store staleWorkerReaper, errWriter *ledger.ErrorWriter, resultCache *ResultCache, broker *sse.Broker) {
	stale, reapedJobIDs, err := store.MarkStaleWorkers(ctx, HeartbeatTimeout)
	if err != nil {
		slog.Error("reaper error", "error", err)
		return
	}
	if stale > 0 {
		slog.Warn("reaper marked stale workers offline", "count", stale)
		// REQ-021: write system_errors for stale worker batch.
		if errWriter != nil {
			errWriter.WriteSystemError(ctx, ledger.SystemErrorRow{
				OccurredAt: time.Now().UTC(),
				Source:     ledger.SysErrSrcWorkerStale,
				Severity:   ledger.SeverityWarning,
				Component:  ledger.CompReaper,
				Message:    fmt.Sprintf("%d workers marked stale", stale),
				Details:    ledger.RunErrorDetails(map[string]any{"stale_count": stale}),
			})
		}
	}
	if len(reapedJobIDs) > 0 {
		slog.Warn("reaper failed orphaned jobs from offline workers", "count", len(reapedJobIDs))
		for _, jobID := range reapedJobIDs {
			jobIDStr := jobID.String()
			if resultCache != nil {
				resultCache.Evict(jobIDStr)
			}
			if broker != nil {
				broker.PublishComplete(jobIDStr, sse.NewEvent("failed", map[string]any{
					"status": "failed",
					"error":  "Worker lost (heartbeat timeout)",
				}))
			}
		}
	}
}
