package ledger

import (
	"context"
	"errors"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"
)

// stubSink is a test double for errorSink that records calls and
// optionally returns a configured error.
type stubSink struct {
	runErrorCalls    int
	systemErrorCalls int
	returnErr        error
}

func (s *stubSink) InsertRunErrors(_ context.Context, _ []RunErrorRow) error {
	s.runErrorCalls++
	return s.returnErr
}

func (s *stubSink) InsertSystemErrors(_ context.Context, _ []SystemErrorRow) error {
	s.systemErrorCalls++
	return s.returnErr
}

func TestWriteRunError_DropsSilentlyWhenSinkErrors(t *testing.T) {
	sentinel := errors.New("CH unavailable")
	stub := &stubSink{returnErr: sentinel}
	w := &ErrorWriter{sink: stub}

	// Must not panic or return error.
	w.WriteRunError(context.Background(), RunErrorRow{
		RunID:      uuid.New(),
		JobID:      uuid.New(),
		OccurredAt: time.Now().UTC(),
		Source:     RunErrSrcEnginePanic,
		Phase:      RunErrPhasePostRun,
		Severity:   SeverityCritical,
		Message:    "test",
	})

	if stub.runErrorCalls != 1 {
		t.Fatalf("expected 1 InsertRunErrors call, got %d", stub.runErrorCalls)
	}
}

func TestWriteSystemError_DropsSilentlyWhenSinkErrors(t *testing.T) {
	sentinel := errors.New("CH unavailable")
	stub := &stubSink{returnErr: sentinel}
	w := &ErrorWriter{sink: stub}

	// Must not panic or return error.
	w.WriteSystemError(context.Background(), SystemErrorRow{
		OccurredAt: time.Now().UTC(),
		Source:     SysErrSrcHandlerPanic,
		Severity:   SeverityCritical,
		Message:    "test panic",
		Component:  CompWeb,
	})

	if stub.systemErrorCalls != 1 {
		t.Fatalf("expected 1 InsertSystemErrors call, got %d", stub.systemErrorCalls)
	}
}

func TestErrorWriter_NilCHClient_IsNoOp(t *testing.T) {
	w := NewErrorWriter(nil)

	// Both calls must be no-ops and must not panic.
	w.WriteRunError(context.Background(), RunErrorRow{
		RunID:      uuid.New(),
		JobID:      uuid.New(),
		OccurredAt: time.Now().UTC(),
		Source:     RunErrSrcEngineRunFailed,
		Phase:      RunErrPhaseInProjection,
		Severity:   SeverityError,
	})
	w.WriteSystemError(context.Background(), SystemErrorRow{
		OccurredAt: time.Now().UTC(),
		Source:     SysErrSrcPrune,
		Severity:   SeverityWarning,
		Component:  CompPrune,
	})
}

func TestErrorWriter_NilReceiver_IsNoOp(t *testing.T) {
	// A nil *ErrorWriter must not panic when methods are called on it.
	var w *ErrorWriter
	w.WriteRunError(context.Background(), RunErrorRow{})
	w.WriteSystemError(context.Background(), SystemErrorRow{})
	w.Close(context.Background())
}

type batchRecordingSink struct {
	mu       sync.Mutex
	runCalls int
	runRows  int
	sysCalls int
	sysRows  int
	delay    time.Duration
}

func (s *batchRecordingSink) InsertRunErrors(_ context.Context, rows []RunErrorRow) error {
	if s.delay > 0 {
		time.Sleep(s.delay)
	}
	s.mu.Lock()
	s.runCalls++
	s.runRows += len(rows)
	s.mu.Unlock()
	return nil
}

func (s *batchRecordingSink) InsertSystemErrors(_ context.Context, rows []SystemErrorRow) error {
	if s.delay > 0 {
		time.Sleep(s.delay)
	}
	s.mu.Lock()
	s.sysCalls++
	s.sysRows += len(rows)
	s.mu.Unlock()
	return nil
}

func TestBufferedErrorWriter_AbsorbsBurstWithoutDroppingAndBatches(t *testing.T) {
	sink := &batchRecordingSink{delay: 5 * time.Millisecond}
	w := newBufferedErrorWriter(sink, errorWriterConfig{
		bufSize:       1024,
		batchSize:     64,
		flushInterval: 20 * time.Millisecond,
		writeTimeout:  2 * time.Second,
	})

	const burst = 200
	var wg sync.WaitGroup
	for i := 0; i < burst; i++ {
		wg.Add(2)
		go func() {
			defer wg.Done()
			w.WriteRunError(context.Background(), RunErrorRow{
				RunID:      uuid.New(),
				JobID:      uuid.New(),
				OccurredAt: time.Now().UTC(),
				Source:     RunErrSrcEngineRunFailed,
				Phase:      RunErrPhaseInProjection,
				Severity:   SeverityError,
			})
		}()
		go func() {
			defer wg.Done()
			w.WriteSystemError(context.Background(), SystemErrorRow{
				OccurredAt: time.Now().UTC(),
				Source:     SysErrSrcHandler5xx,
				Severity:   SeverityError,
				Component:  CompWeb,
			})
		}()
	}
	wg.Wait()

	closeCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	w.Close(closeCtx)

	dropRun, dropSys := w.DroppedCounts()
	if dropRun != 0 || dropSys != 0 {
		t.Fatalf("expected 0 dropped rows under %d-row burst, got run=%d sys=%d", burst, dropRun, dropSys)
	}

	sink.mu.Lock()
	defer sink.mu.Unlock()
	if sink.runRows != burst {
		t.Fatalf("runRows = %d, want %d", sink.runRows, burst)
	}
	if sink.sysRows != burst {
		t.Fatalf("sysRows = %d, want %d", sink.sysRows, burst)
	}
	if sink.runCalls >= burst/2 || sink.sysCalls >= burst/2 {
		t.Fatalf("expected batching to coalesce calls (< %d), got runCalls=%d sysCalls=%d",
			burst/2, sink.runCalls, sink.sysCalls)
	}
}

func TestBufferedErrorWriter_FlushesLowVolumeOnTimer(t *testing.T) {
	sink := &batchRecordingSink{}
	w := newBufferedErrorWriter(sink, errorWriterConfig{
		bufSize:       64,
		batchSize:     32,
		flushInterval: 15 * time.Millisecond,
		writeTimeout:  2 * time.Second,
	})
	defer w.Close(context.Background())

	w.WriteSystemError(context.Background(), SystemErrorRow{
		OccurredAt: time.Now().UTC(),
		Source:     SysErrSrcPrune,
		Severity:   SeverityWarning,
		Component:  CompPrune,
	})

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		sink.mu.Lock()
		got := sink.sysRows
		sink.mu.Unlock()
		if got == 1 {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("low-volume system error was not flushed on timer before Close")
}

func TestBufferedErrorWriter_CloseIsIdempotentAndWriteAfterCloseIsSafe(t *testing.T) {
	sink := &batchRecordingSink{}
	w := newBufferedErrorWriter(sink, errorWriterConfig{
		bufSize:       64,
		batchSize:     16,
		flushInterval: 50 * time.Millisecond,
		writeTimeout:  time.Second,
	})
	w.Close(context.Background())
	w.Close(context.Background())
	// Must not panic on write after close.
	w.WriteRunError(context.Background(), RunErrorRow{Source: RunErrSrcEnginePanic})
	w.WriteSystemError(context.Background(), SystemErrorRow{Source: SysErrSrcHandlerPanic})
}
