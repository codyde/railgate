//! railgate relay: the server side of a self-hostable localhost tunnel.
//!
//! Public surface:
//! * [`RelayConfig`] — environment-configured relay settings.
//! * [`serve`] / [`serve_with_shutdown`] — run on a pre-bound
//!   [`tokio::net::TcpListener`].
//! * [`RelayHandle`] — spawn a relay and shut it down gracefully.
//!
//! The wire contract lives in `railgate-proto`; this crate only consumes it.
//! All tunnel traffic is multiplexed over one WebSocket per session (yamux),
//! with per-tunnel HTTP/1.1 connection pooling and end-to-end backpressure.

pub mod config;
pub mod store;

mod access;
mod acme;
mod body;
mod connect;
mod dashboard;
mod fastpath;
mod forward;
mod metrics;
mod path_mode;
mod peers;
mod pool;
mod server;
mod session;
mod state;
mod tcp;
mod tls;
mod v2;

/// Per-connection hyper HTTP/1.1 read/write buffer cap. Hyper defaults to
/// ~417 KiB per direction; with one connection per direction per tunnel this
/// dominates relay memory for many concurrent slow downloads.
pub(crate) const HTTP_MAX_BUF_SIZE: usize = 16 * 1024;

/// Value of the `Server` header on relay-generated responses.
pub(crate) const SERVER_HEADER: &str = concat!("railgate/", env!("CARGO_PKG_VERSION"));

pub use config::RelayConfig;
#[doc(hidden)]
pub use fastpath::fastpath_hits;
pub use server::{serve, serve_with_shutdown, RelayHandle};
pub use store::TunnelRecord;
