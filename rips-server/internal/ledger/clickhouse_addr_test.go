package ledger

import "testing"

// nativeAddr derives the native-protocol host:port from the operator's
// HTTP URL plus an optional override port. These cases pin the
// reasonable variations operators paste into CLICKHOUSE_URL.
func TestNativeAddr(t *testing.T) {
	cases := []struct {
		name        string
		url         string
		port        int
		want        string
		expectError bool
	}{
		{"http url default port", "http://localhost:8123", 0, "localhost:9000", false},
		{"http url explicit port", "http://localhost:8123", 9001, "localhost:9001", false},
		{"https url", "https://ch.example.com:8443", 0, "ch.example.com:9000", false},
		{"ipv4 address", "http://192.0.2.20:8123", 0, "192.0.2.20:9000", false},
		{"bare host:port (no scheme)", "localhost:8123", 0, "localhost:9000", false},
		{"bare host (no port)", "ch.internal", 0, "ch.internal:9000", false},
		{"empty url errors", "", 0, "", true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := nativeAddr(tc.url, tc.port)
			if tc.expectError {
				if err == nil {
					t.Fatalf("expected error for %q, got %q", tc.url, got)
				}
				return
			}
			if err != nil {
				t.Fatalf("unexpected error for %q: %v", tc.url, err)
			}
			if got != tc.want {
				t.Errorf("nativeAddr(%q, %d) = %q, want %q", tc.url, tc.port, got, tc.want)
			}
		})
	}
}
