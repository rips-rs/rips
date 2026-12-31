//go:build !windows

package engine

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"syscall"
)

// setupProcessGroup configures the engine subprocess to run in its own
// Unix process group so signals sent to the group propagate to the
// engine and every child it spawns. This is what Kill relies on: when
// the coordinator cancels a job, it sends SIGTERM to the whole group,
// not just the main engine PID.
func setupProcessGroup(cmd *exec.Cmd) {
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
}

// Kill sends SIGTERM to the engine's process group for graceful
// cancellation. Falls back to a direct signal on the PID if the group
// signal fails (rare — usually means the group was already cleaned up
// by the kernel because the main process already exited).
func Kill(pid int) error {
	return signalProcessGroup(pid, syscall.SIGTERM)
}

// ForceKill sends SIGKILL to the engine's process group (falling back to the
// PID) when graceful termination times out.
func ForceKill(pid int) error {
	return signalProcessGroup(pid, syscall.SIGKILL)
}

func signalProcessGroup(pid int, sig syscall.Signal) error {
	if err := syscall.Kill(-pid, sig); err != nil {
		if killErr := syscall.Kill(pid, sig); killErr != nil {
			if errors.Is(killErr, syscall.ESRCH) {
				return os.ErrProcessDone
			}
			return fmt.Errorf("signal %s pid %d: %w", sig, pid, killErr)
		}
	}
	return nil
}

type fileInodeIdentity struct {
	ino uint64
	dev uint64
}

func statFileInode(info os.FileInfo) fileInodeIdentity {
	if st, ok := info.Sys().(*syscall.Stat_t); ok && st != nil {
		return fileInodeIdentity{
			ino: st.Ino,
			dev: uint64(st.Dev),
		}
	}
	return fileInodeIdentity{}
}
