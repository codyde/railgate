//! railgate plugin protocol v1: types, host and Rust SDK.
//!
//! - [`types`] — serde types for every protocol method and JSON-RPC envelope.
//! - [`host`] — used by the `railgate` CLI: discovery, spawning a plugin and
//!   making calls while servicing the plugin's `ui/*` requests.
//! - [`sdk`] — used by plugins (e.g. the Cloudflare and Namecheap DNS
//!   plugins): implement [`sdk::Plugin`] and call [`sdk::serve`].
//!
//! See `docs/v2/DESIGN.md`, "Plugin protocol (v1)" and "DNS plugins".

pub mod host;
pub mod sdk;
pub mod types;

pub use host::{
    find_plugin, list_plugins, plugins_dir, NoopUi, PluginError, PluginInfo, PluginProcess,
    PluginResult, PluginUi, ScriptedUi, UiCall,
};
pub use types::*;
