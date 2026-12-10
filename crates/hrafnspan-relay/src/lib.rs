//! Relay protocol plus separately selectable server and client implementations.
//! `--no-default-features --features server` builds the standalone server
//! without hrafnspan-punch, EasyTier-derived traversal code, or desktop helpers.
mod protocol;
pub use protocol::*;
#[cfg(feature = "server")]
mod bandwidth;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub use server::{Relay, RelayLimits};
#[cfg(feature = "server")]
mod stun_server;
#[cfg(feature = "server")]
pub use stun_server::spawn_stun_server;
#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
pub use client::*;
#[cfg(feature = "client")]
pub(crate) use client::{local_ipv6_towards, resolve_all};
#[cfg(feature = "client")]
pub mod sym_punch;
#[cfg(feature = "client")]
pub use sym_punch::{punch_direct, punch_via_relay_sym, SymPunchOptions};
