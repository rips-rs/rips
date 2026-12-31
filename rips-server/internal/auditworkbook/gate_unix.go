//go:build !windows

package auditworkbook

import (
	"os/exec"
	"syscall"
	"time"
)

// configureSofficeTimeoutKill runs soffice in its own process group so context
// cancellation kills both the wrapper script and child soffice.bin processes,
// preventing CombinedOutput from hanging on inherited stdout/stderr pipes.
func configureSofficeTimeoutKill(cmd *exec.Cmd) {
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Cancel = func() error {
		if cmd.Process == nil {
			return nil
		}
		if err := syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL); err != nil {
			return cmd.Process.Kill()
		}
		return nil
	}
	cmd.WaitDelay = 2 * time.Second
}
