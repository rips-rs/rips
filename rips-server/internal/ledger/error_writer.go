package ledger

import (
	"context"
	"log/slog"
	"sync"
	"sync/atomic"
	"time"
)

const (
	errorWriterBufSize       = 1024
	errorWriterBatchSize     = 64
	errorWriterFlushInterval = 100 * time.Millisecond
	errorWriterTimeout       = 5 * time.Second
)

// ErrorSink is the write-side interface satisfied by *CHClient.
// Exported so packages outside ledger can inject test stubs into
// NewErrorWriterFromSink. All production code uses *CHClient.
type ErrorSink interface {
	InsertRunErrors(ctx context.Context, rows []RunErrorRow) error
	InsertSystemErrors(ctx context.Context, rows []SystemErrorRow) error
}

// errorSink is the package-private alias retained for internal callers
// that were written before ErrorSink was exported.
type errorSink = ErrorSink

type errorWriterConfig struct {
	bufSize       int
	batchSize     int
	flushInterval time.Duration
	writeTimeout  time.Duration
}

// ErrorWriter is a thin façade over the two error-insert CH methods.
// It is nil-safe: when the underlying sink is nil (typically because CH
// is unreachable at server startup), calls are silently dropped. This
// allows callers to call WriteRunError and WriteSystemError
// unconditionally without nil-checking at every site.
//
// When constructed via NewErrorWriter (production *CHClient), rows are
// enqueued into a buffered channel and flushed in batches by a dedicated
// background goroutine so bursts of HTTP 5xx/panic or job errors never stall
// callers and are not dropped under transient load. Call Close(ctx) during
// shutdown to flush buffered rows before closing ClickHouse.
// NewErrorWriterFromSink keeps synchronous delivery for deterministic unit tests.
type ErrorWriter struct {
	sink ErrorSink

	// Buffered async mode fields (all nil in synchronous NewErrorWriterFromSink mode).
	runCh         chan RunErrorRow
	sysCh         chan SystemErrorRow
	stopCh        chan struct{}
	doneCh        chan struct{}
	batchSize     int
	flushInterval time.Duration
	writeTimeout  time.Duration
	closed        atomic.Bool
	closeOnce     sync.Once
	droppedRun    atomic.Uint64
	droppedSys    atomic.Uint64
}

// NewErrorWriter constructs a buffered, batching ErrorWriter backed by ch.
// Pass nil for ch to get a no-op writer (used when ClickHouse is unreachable
// at server startup or in test environments that do not need CH writes).
func NewErrorWriter(ch *CHClient) *ErrorWriter {
	if ch == nil {
		return &ErrorWriter{sink: nil}
	}
	return newBufferedErrorWriter(ch, errorWriterConfig{
		bufSize:       errorWriterBufSize,
		batchSize:     errorWriterBatchSize,
		flushInterval: errorWriterFlushInterval,
		writeTimeout:  errorWriterTimeout,
	})
}

func newBufferedErrorWriter(s ErrorSink, cfg errorWriterConfig) *ErrorWriter {
	if s == nil {
		return &ErrorWriter{sink: nil}
	}
	if cfg.bufSize <= 0 {
		cfg.bufSize = errorWriterBufSize
	}
	if cfg.batchSize <= 0 {
		cfg.batchSize = errorWriterBatchSize
	}
	if cfg.flushInterval <= 0 {
		cfg.flushInterval = errorWriterFlushInterval
	}
	if cfg.writeTimeout <= 0 {
		cfg.writeTimeout = errorWriterTimeout
	}
	w := &ErrorWriter{
		sink:          s,
		runCh:         make(chan RunErrorRow, cfg.bufSize),
		sysCh:         make(chan SystemErrorRow, cfg.bufSize),
		stopCh:        make(chan struct{}),
		doneCh:        make(chan struct{}),
		batchSize:     cfg.batchSize,
		flushInterval: cfg.flushInterval,
		writeTimeout:  cfg.writeTimeout,
	}
	go w.runLoop()
	return w
}

// NewErrorWriterFromSink constructs a synchronous ErrorWriter backed by an
// arbitrary ErrorSink. Intended for unit tests that inject stub sinks without
// a live ClickHouse connection. Pass nil for a no-op writer.
func NewErrorWriterFromSink(s ErrorSink) *ErrorWriter {
	return &ErrorWriter{sink: s}
}

// Close flushes all queued error rows and stops the background writer.
// Safe to call on nil receivers, synchronous writers, and multiple times.
func (w *ErrorWriter) Close(ctx context.Context) {
	if w == nil || w.stopCh == nil {
		return
	}
	w.closeOnce.Do(func() {
		w.closed.Store(true)
		close(w.stopCh)
	})
	if ctx == nil {
		<-w.doneCh
		return
	}
	select {
	case <-w.doneCh:
	case <-ctx.Done():
	}
}

// DroppedCounts returns the cumulative counts of run_errors and system_errors
// rows dropped because the in-memory buffer filled during a sustained ClickHouse
// stall.
func (w *ErrorWriter) DroppedCounts() (runDropped, sysDropped uint64) {
	if w == nil {
		return 0, 0
	}
	return w.droppedRun.Load(), w.droppedSys.Load()
}

func (w *ErrorWriter) flushRunBatch(batch []RunErrorRow) []RunErrorRow {
	if len(batch) == 0 {
		return batch
	}
	writeCtx, cancel := context.WithTimeout(context.Background(), w.writeTimeout)
	defer cancel()
	if err := w.sink.InsertRunErrors(writeCtx, batch); err != nil {
		slog.Warn("run_errors batch write failed",
			"rows", len(batch),
			"first_run_id", batch[0].RunID,
			"first_source", batch[0].Source,
			"error", err,
		)
	}
	return batch[:0]
}

func (w *ErrorWriter) flushSysBatch(batch []SystemErrorRow) []SystemErrorRow {
	if len(batch) == 0 {
		return batch
	}
	writeCtx, cancel := context.WithTimeout(context.Background(), w.writeTimeout)
	defer cancel()
	if err := w.sink.InsertSystemErrors(writeCtx, batch); err != nil {
		slog.Warn("system_errors batch write failed",
			"rows", len(batch),
			"first_source", batch[0].Source,
			"error", err,
		)
	}
	return batch[:0]
}

func (w *ErrorWriter) runLoop() {
	defer close(w.doneCh)

	runBatch := make([]RunErrorRow, 0, w.batchSize)
	sysBatch := make([]SystemErrorRow, 0, w.batchSize)

	var timer *time.Timer
	var timerCh <-chan time.Time
	armTimer := func() {
		if timer == nil {
			timer = time.NewTimer(w.flushInterval)
			timerCh = timer.C
		}
	}
	stopTimer := func() {
		if timer != nil {
			if !timer.Stop() {
				select {
				case <-timer.C:
				default:
				}
			}
			timer = nil
			timerCh = nil
		}
	}
	defer stopTimer()

	drainAndFlushAll := func() {
		for {
			select {
			case row := <-w.runCh:
				runBatch = append(runBatch, row)
				if len(runBatch) >= w.batchSize {
					runBatch = w.flushRunBatch(runBatch)
				}
			default:
				goto drainSys
			}
		}
	drainSys:
		runBatch = w.flushRunBatch(runBatch)
		for {
			select {
			case row := <-w.sysCh:
				sysBatch = append(sysBatch, row)
				if len(sysBatch) >= w.batchSize {
					sysBatch = w.flushSysBatch(sysBatch)
				}
			default:
				sysBatch = w.flushSysBatch(sysBatch)
				return
			}
		}
	}

	for {
		select {
		case row := <-w.runCh:
			runBatch = append(runBatch, row)
			for len(runBatch) < w.batchSize {
				select {
				case more := <-w.runCh:
					runBatch = append(runBatch, more)
				default:
					goto runDrained
				}
			}
		runDrained:
			if len(runBatch) >= w.batchSize {
				runBatch = w.flushRunBatch(runBatch)
				if len(sysBatch) == 0 {
					stopTimer()
				}
			} else {
				armTimer()
			}

		case row := <-w.sysCh:
			sysBatch = append(sysBatch, row)
			for len(sysBatch) < w.batchSize {
				select {
				case more := <-w.sysCh:
					sysBatch = append(sysBatch, more)
				default:
					goto sysDrained
				}
			}
		sysDrained:
			if len(sysBatch) >= w.batchSize {
				sysBatch = w.flushSysBatch(sysBatch)
				if len(runBatch) == 0 {
					stopTimer()
				}
			} else {
				armTimer()
			}

		case <-timerCh:
			timer = nil
			timerCh = nil
			runBatch = w.flushRunBatch(runBatch)
			sysBatch = w.flushSysBatch(sysBatch)

		case <-w.stopCh:
			stopTimer()
			drainAndFlushAll()
			return
		}
	}
}

// WriteRunError writes a single run-scoped error row to the `run_errors`
// table. On CH failure the error is logged via slog.Warn and dropped —
// consistent with every other tracestore writer in this codebase. The
// method never panics or propagates the error to the caller.
func (w *ErrorWriter) WriteRunError(ctx context.Context, row RunErrorRow) {
	if w == nil || w.sink == nil {
		return
	}
	if w.runCh == nil {
		if err := w.sink.InsertRunErrors(ctx, []RunErrorRow{row}); err != nil {
			slog.Warn("run_errors write failed",
				"run_id", row.RunID,
				"source", row.Source,
				"error", err,
			)
		}
		return
	}
	if w.closed.Load() {
		return
	}
	select {
	case w.runCh <- row:
	case <-w.stopCh:
	default:
		dropped := w.droppedRun.Add(1)
		slog.Warn("run_errors write dropped (buffer full)",
			"run_id", row.RunID,
			"source", row.Source,
			"dropped_total", dropped,
		)
	}
}

// WriteSystemError writes a single system-level error row to the
// `system_errors` table. On CH failure the error is logged via slog.Warn
// and dropped. The method never panics or propagates the error.
func (w *ErrorWriter) WriteSystemError(ctx context.Context, row SystemErrorRow) {
	if w == nil || w.sink == nil {
		return
	}
	if w.sysCh == nil {
		if err := w.sink.InsertSystemErrors(ctx, []SystemErrorRow{row}); err != nil {
			slog.Warn("system_errors write failed",
				"source", row.Source,
				"error", err,
			)
		}
		return
	}
	if w.closed.Load() {
		return
	}
	select {
	case w.sysCh <- row:
	case <-w.stopCh:
	default:
		dropped := w.droppedSys.Add(1)
		slog.Warn("system_errors write dropped (buffer full)",
			"source", row.Source,
			"dropped_total", dropped,
		)
	}
}
