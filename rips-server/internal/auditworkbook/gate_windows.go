//go:build windows

package auditworkbook

import (
	"os/exec"
	"time"
)

func configureSofficeTimeoutKill(cmd *exec.Cmd) {
	cmd.WaitDelay = 2 * time.Second
}
