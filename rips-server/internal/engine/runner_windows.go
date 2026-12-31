//go:build windows

package engine

import (
	"fmt"
	"os"
	"os/exec"
)

// setupProcessGroup is a no-op on Windows. Windows doesn't have the
// Unix process-group signal model; subprocess cancellation is done
// via a direct TerminateProcess call on the main PID from Kill.
// If the engine ever spawns its own subprocesses on Windows that need
// to be cancelled with the parent, we'd need to create a Windows Job
// Object here and attach the process to it — not required today because
// the Rust engine binary runs in a single process.
func setupProcessGroup(cmd *exec.Cmd) {
	// intentionally empty
}

// Kill terminates the engine process via os.Process.Kill, which on
// Windows invokes TerminateProcess. This is a hard termination, not
// graceful — the engine has no in-flight state that needs clean
// shutdown (each job writes its manifest on the happy path only),
// so an abrupt exit is acceptable for a cancellation request.
func Kill(pid int) error {
	proc, err := os.FindProcess(pid)
	if err != nil {
		return fmt.Errorf("find pid %d: %w", pid, err)
	}
	if err := proc.Kill(); err != nil {
		return fmt.Errorf("kill pid %d: %w", pid, err)
	}
	return nil
}

// ForceKill is identical to Kill on Windows (TerminateProcess).
func ForceKill(pid int) error {
	return Kill(pid)
}

type fileInodeIdentity struct{}

func statFileInode(_ os.FileInfo) fileInodeIdentity {
	return fileInodeIdentity{}
}
