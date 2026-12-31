package config

import (
	"strings"
	"testing"
)

func TestConfigValidate_RejectsUnknownWorkerMode(t *testing.T) {
	for _, valid := range []WorkerMode{WorkerModeLocal, WorkerModeRemote, WorkerModeHybrid} {
		cfg := &Config{WorkerMode: valid}
		if err := cfg.Validate(); err != nil {
			t.Errorf("Validate(%q) unexpected error: %v", valid, err)
		}
	}

	for _, bad := range []WorkerMode{"", "locla", "LOCAL", "distributed"} {
		cfg := &Config{WorkerMode: bad}
		err := cfg.Validate()
		if err == nil {
			t.Errorf("Validate(%q) expected error, got nil", bad)
			continue
		}
		if !strings.Contains(err.Error(), "RIPS_WORKER_MODE") {
			t.Errorf("Validate(%q) error = %q, want mention of RIPS_WORKER_MODE", bad, err.Error())
		}
	}
}

func TestDBConfig_DSNUrlEscapesCredentials(t *testing.T) {
	db := DBConfig{
		DBHost:     "db.internal",
		DBPort:     5433,
		DBName:     "rips",
		DBUser:     "rips_user",
		DBPassword: "p@ss/word?",
		DBSSLMode:  "require",
	}
	got := db.DSN()
	want := "postgres://rips_user:p@ss%2Fword%3F@db.internal:5433/rips?sslmode=require"
	if got != want {
		t.Fatalf("DSN() = %q, want %q", got, want)
	}
}
