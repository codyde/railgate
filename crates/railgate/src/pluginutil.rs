//! Shared provider-plugin plumbing used by `setup`, `connect`, `domain`,
//! `reset` and `plugin list`.

use anyhow::{bail, Result};
use railgate_plugin::host::{find_plugin, PluginError, PluginProcess};
use railgate_plugin::types::{Capability, InitializeResult, METHOD_NOT_FOUND, NOT_AUTHENTICATED};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::pluginui::TerminalUi;
use crate::ui::Style;

/// Locate a plugin or return a user-facing install hint.
pub fn require_plugin(name: &str) -> Result<PathBuf> {
    find_plugin(name).ok_or_else(|| anyhow::anyhow!("{}", missing_plugin_message(name)))
}

pub fn missing_plugin_message(name: &str) -> String {
    format!(
        "plugin `railgate-{name}` was not found.\n  \
         Install it (for example `cargo install railgate-{name}`) or place it in \
         $RAILGATE_PLUGIN_DIR,\n  ~/.config/railgate/plugins, or PATH.\n  \
         If you already deployed a relay yourself, use `railgate setup --manual` instead."
    )
}

/// Spawn a plugin and complete the `initialize` handshake.
pub async fn spawn_initialized(
    name: &str,
    style: Style,
) -> Result<(PluginProcess, InitializeResult)> {
    let path = require_plugin(name)?;
    let ui = Arc::new(TerminalUi::new(style));
    let process = PluginProcess::spawn(&path, ui).await?;
    let info = match tokio::time::timeout(Duration::from_secs(10), process.initialize()).await {
        Ok(result) => result?,
        Err(_) => {
            bail!(
                "plugin `railgate-{name}` did not answer initialize within 10s;                  check that it is a railgate plugin"
            )
        }
    };
    Ok((process, info))
}

pub fn require_capability(
    info: &InitializeResult,
    capability: Capability,
    what: &str,
) -> Result<()> {
    if !info.supports(capability) {
        bail!(
            "plugin `railgate-{}` does not support {what} (missing capability {:?})",
            info.name,
            capability
        );
    }
    Ok(())
}

/// Ask the plugin who it is; log in once if it reports `-32001`.
///
/// Plugins without the `auth` capability, or ones that do not implement
/// `auth/whoami`, are left alone.
pub async fn ensure_authenticated(process: &PluginProcess, info: &InitializeResult) -> Result<()> {
    if !info.supports(Capability::Auth) {
        return Ok(());
    }
    match process.auth_whoami().await {
        Ok(_) => Ok(()),
        Err(PluginError::Rpc {
            code: NOT_AUTHENTICATED,
            ..
        }) => {
            process
                .auth_login()
                .await
                .map_err(|err| anyhow::anyhow!("authentication failed: {err}"))?;
            process
                .auth_whoami()
                .await
                .map_err(|err| anyhow::anyhow!("still not authenticated after login: {err}"))?;
            Ok(())
        }
        // Plugin said it does not implement whoami: treat as no auth needed.
        Err(PluginError::Rpc {
            code: METHOD_NOT_FOUND,
            ..
        }) => Ok(()),
        Err(err) => Err(anyhow::anyhow!(
            "could not check provider authentication: {err}"
        )),
    }
}
