//go:build windows

package api

import (
	"net"

	"github.com/Microsoft/go-winio"
)

// PipeSDDL is the DACL applied to the API named pipe.
//
//   - SY = LocalSystem  -> GENERIC_ALL
//   - OW = OWNER RIGHTS -> GENERIC_ALL (the account that created the pipe,
//     i.e. the user running VIIPER / the agent)
//
// Everyone else is denied by the absence of an ACE. This replaces the TCP
// "localhost is unauthenticated" model: the kernel checks the DACL before the
// first byte, so no handshake is needed.
const PipeSDDL = "D:P(A;;GA;;;SY)(A;;GA;;;OW)"

// listenNamedPipe creates the API listener on a Windows named pipe.
//
// Byte mode is deliberate: the VIIPER protocol is a byte stream
// (NUL-terminated command, one-line JSON response, raw HID frames on the
// device stream). Message mode would change io.ReadFull semantics.
func listenNamedPipe(name string) (net.Listener, error) {
	return winio.ListenPipe(name, &winio.PipeConfig{
		SecurityDescriptor: PipeSDDL,
		MessageMode:        false,
	})
}
