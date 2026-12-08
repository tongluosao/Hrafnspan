//go:build !windows

package api

import (
	"errors"
	"net"
)

// listenNamedPipe is only implemented on Windows. This stub keeps the rest of
// the tree (including upstream's Linux code paths) compiling; build.ps1 only
// targets Windows.
func listenNamedPipe(string) (net.Listener, error) {
	return nil, errors.New("named-pipe API is only supported on Windows")
}
