package api

import "time"

// ServerConfig represents the server subcommand configuration.
type ServerConfig struct {
	Addr string `help:"API server listen address" default:":3242" env:"VIIPER_API_ADDR"`
	// Pipe is the Windows named-pipe path for the control API, e.g.
	// \\.\pipe\Hrafnspan.VIIPER.1234.abcd1234.
	//
	// FORK (third_party/hid/viiper-pipe): when non-empty the API listens ONLY
	// on this pipe and Addr is ignored; when empty the behaviour is identical
	// to upstream VIIPER 0.9.0.
	Pipe string `help:"Windows named-pipe path for the control API (disables the TCP API listener)" default:"" env:"VIIPER_API_PIPE"`
	DeviceHandlerConnectTimeout time.Duration `help:"Time before auto-cleanup occurs when device handler has no active connection" default:"5s" env:"VIIPER_API_DEVICE_HANDLER_TIMEOUT"`
	AutoAttachLocalClient       bool          `help:"Controls usbip-client on localhost to auto-attach devices added to the virtual bus" default:"true" env:"VIIPER_API_AUTO_ATTACH_LOCAL_CLIENT"`
	RequireLocalHostAuth        bool          `help:"Require authentication for clients connecting from localhost" default:"false" env:"VIIPER_API_REQUIRE_LOCALHOST_AUTH"`
	ConnectionTimeout           time.Duration `kong:"-"`
	PlatformOpts                `embed:""`
	// password for api (remote) server auth (ALWAYS read from file)
	Password string `kong:"-"`
}
