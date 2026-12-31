// Package sse provides a per-job Server-Sent Events fan-out broker.
//
// The broker maintains a map of job ID → subscriber channels. When the engine
// runner emits a progress event, the manager publishes it to the broker, which
// fans out to all connected SSE clients watching that job.
package sse

import (
	"encoding/json"
	"log/slog"
	"sync"
)

// Event is a single SSE event sent to the browser.
type Event struct {
	// SSE event type (e.g. "phase", "progress", "completed").
	Name string
	// JSON-encoded data payload.
	Data []byte
}

// NewEvent creates an Event with the given name and JSON-serializable data.
// If marshaling fails, logs the error and emits "{}" so SSE frames remain valid JSON.
func NewEvent(name string, data any) Event {
	b, err := json.Marshal(data)
	if err != nil {
		slog.Error("failed to marshal SSE event payload", "event", name, "error", err)
		b = []byte("{}")
	}
	return Event{Name: name, Data: b}
}

// Subscriber receives events on its channel.
// Call Close() when the client disconnects.
type Subscriber struct {
	ch     chan Event
	closer sync.Once
}

// Ch returns the read-only event channel for this subscriber.
func (s *Subscriber) Ch() <-chan Event {
	return s.ch
}

// Close closes the subscriber's channel. Safe to call multiple times.
func (s *Subscriber) Close() {
	s.closer.Do(func() {
		close(s.ch)
	})
}

// Broker manages per-job SSE subscriber lists.
// Thread-safe for concurrent Publish/Subscribe/Unsubscribe.
type Broker struct {
	mu   sync.RWMutex
	subs map[string][]*Subscriber // job ID → subscribers
}

// NewBroker creates a new SSE broker.
func NewBroker() *Broker {
	return &Broker{
		subs: make(map[string][]*Subscriber),
	}
}

// Subscribe registers a new subscriber for the given job ID.
// Returns a Subscriber whose Ch() receives events. The caller must call
// Unsubscribe when the client disconnects.
func (b *Broker) Subscribe(jobID string) *Subscriber {
	sub := &Subscriber{
		ch: make(chan Event, 32), // buffer to avoid blocking publisher
	}

	b.mu.Lock()
	b.subs[jobID] = append(b.subs[jobID], sub)
	b.mu.Unlock()

	return sub
}

// Unsubscribe removes a subscriber and closes its channel.
func (b *Broker) Unsubscribe(jobID string, sub *Subscriber) {
	b.mu.Lock()
	defer b.mu.Unlock()

	subs := b.subs[jobID]
	for i, s := range subs {
		if s == sub {
			// Remove by swapping with last element
			subs[i] = subs[len(subs)-1]
			subs = subs[:len(subs)-1]
			break
		}
	}

	if len(subs) == 0 {
		delete(b.subs, jobID)
	} else {
		b.subs[jobID] = subs
	}

	sub.Close()
}

// Publish sends an event to all subscribers for the given job ID.
// Non-blocking: if a subscriber's buffer is full, the event is dropped for
// that subscriber (slow clients don't block the engine).
func (b *Broker) Publish(jobID string, event Event) {
	b.mu.RLock()
	defer b.mu.RUnlock()

	for _, sub := range b.subs[jobID] {
		select {
		case sub.ch <- event:
		default:
			// Subscriber buffer full — drop event for this client
		}
	}
}

// PublishComplete sends a final event and closes all subscribers for a job.
// Used when a job reaches a terminal state (completed/failed/cancelled).
//
// Drains any backlog in the subscriber channel before sending the terminal
// event. High-volume runs (many scenarios × many blocks × many months) emit
// enough block_month_result events to keep the 32-slot channel buffer full
// the whole time; without the drain, the terminal event hits the same full
// buffer as the regular Publish path and gets silently dropped, leaving the
// browser stuck on the last block_progress it saw. Non-terminal events are
// still allowed to drop under pressure (by design in Publish).
func (b *Broker) PublishComplete(jobID string, event Event) {
	b.mu.Lock()
	defer b.mu.Unlock()

	subs := b.subs[jobID]
	delete(b.subs, jobID)

	for _, sub := range subs {
		for {
			select {
			case _, ok := <-sub.ch:
				if ok {
					continue
				}
			default:
			}
			break
		}
		select {
		case sub.ch <- event:
		default:
		}
		sub.Close()
	}
}
