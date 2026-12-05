//! Namecheap DNS plugin for railgate v2.
//!
//! Implements the `auth` and `dns` capabilities of the railgate plugin
//! protocol (v1) on top of the Namecheap XML API. The interesting part is the
//! write path: `domains.dns.setHosts` replaces the whole host list, so every
//! upsert/delete is a read-merge-write cycle that refuses to write when the
//! read is not complete.

mod api;
mod auth;
mod convert;
mod plugin;

pub use plugin::NamecheapPlugin;

/// Serve the plugin on stdin/stdout (called by `main`).
pub async fn run() -> anyhow::Result<()> {
    railgate_plugin::sdk::serve(NamecheapPlugin::new()).await
}
