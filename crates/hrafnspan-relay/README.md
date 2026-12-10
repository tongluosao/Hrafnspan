# Relay components

- `protocol.rs`: wire format, room names and HMAC authentication.
- `server.rs` / `bandwidth.rs`: connection admission, pairing and forwarding.
- `stun_server.rs`: optional STUN Binding responder only.
- `client.rs` / `sym_punch.rs`: client dialling, candidate collection and NAT traversal.

The default features preserve the existing library API and legacy executable.
Desktop release scripts no longer build or bundle the relay server. Client traversal requires the `client` feature. A server-only
build is available with:

```sh
cargo build -p hrafnspan-relay --no-default-features --features server
```

That production dependency graph excludes `hrafnspan-punch` and
`hrafnspan-common`. The separately buildable server source is staged under `relay/` in the
Hrafnspan-server repository. The old server feature and entry point remain only
for source compatibility and regression tests; deployment packages belong to
the server repository.

All extracted source retains AGPL-3.0-or-later. Removing a dependency does not
grant permission to relicense existing code under MIT.
