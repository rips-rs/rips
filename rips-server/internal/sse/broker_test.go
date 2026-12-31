package sse

import (
	"fmt"
	"math"
	"sync"
	"testing"
)

func TestBrokerPublishCompleteDrainsFullBufferAndDeliversTerminalEvent(t *testing.T) {
	b := NewBroker()
	jobID := "job-full-buffer"
	sub := b.Subscribe(jobID)

	// Fill the 32-slot subscriber buffer completely (plus extra dropped events).
	for i := 0; i < 64; i++ {
		b.Publish(jobID, NewEvent("progress", map[string]int{"seq": i}))
	}

	b.PublishComplete(jobID, NewEvent("completed", map[string]string{"status": "completed"}))

	var events []Event
	for ev := range sub.Ch() {
		events = append(events, ev)
	}

	if len(events) != 1 {
		t.Fatalf("expected exactly 1 terminal event after backlog drain, got %d", len(events))
	}
	if events[0].Name != "completed" {
		t.Fatalf("expected terminal event 'completed', got %q", events[0].Name)
	}
}

func TestBrokerConcurrentPublishCompleteAndUnsubscribeStress(t *testing.T) {
	const goroutines = 100
	const iterations = 50

	for iter := 0; iter < iterations; iter++ {
		b := NewBroker()
		jobID := fmt.Sprintf("job-%d", iter)

		subs := make([]*Subscriber, goroutines)
		for i := 0; i < goroutines; i++ {
			subs[i] = b.Subscribe(jobID)
		}

		start := make(chan struct{})
		var wg sync.WaitGroup
		wg.Add(goroutines)

		for i := 0; i < goroutines; i++ {
			i := i
			go func() {
				defer wg.Done()
				<-start
				switch i % 3 {
				case 0:
					for j := 0; j < 20; j++ {
						b.Publish(jobID, NewEvent("progress", map[string]int{"g": i, "j": j}))
					}
				case 1:
					b.Unsubscribe(jobID, subs[i])
				case 2:
					b.PublishComplete(jobID, NewEvent("completed", map[string]int{"g": i}))
				}
			}()
		}

		close(start)
		wg.Wait()

		// Clean up any remaining subscribers; Unsubscribe after PublishComplete must be a safe no-op.
		for _, sub := range subs {
			b.Unsubscribe(jobID, sub)
		}
	}
}

func TestNewEvent_MarshalErrorFallsBackToEmptyJSONObject(t *testing.T) {
	ev := NewEvent("progress", math.NaN())
	if string(ev.Data) != "{}" {
		t.Fatalf("NewEvent(NaN).Data = %q, want %q", string(ev.Data), "{}")
	}
}
