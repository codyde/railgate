//! `railgate auth login|logout|whoami <plugin>`: provider-owned credentials
//! through the plugin protocol.

use anyhow::Result;
use railgate_plugin::types::{AuthResult, Capability};

use crate::pluginutil::{require_capability, spawn_initialized};
use crate::ui::{print_success, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthAction {
    Login,
    Logout,
    Whoami,
}

pub async fn run(action: AuthAction, plugin: &str, style: Style) -> Result<()> {
    let plugin = plugin.trim();
    if plugin.is_empty() {
        anyhow::bail!("plugin name must not be empty");
    }

    let (process, info) = spawn_initialized(plugin, style).await?;
    let result = async {
        require_capability(&info, Capability::Auth, "auth/*")?;
        let message = match action {
            AuthAction::Login => {
                let AuthResult { account } = process.auth_login().await?;
                match account {
                    Some(account) => format!("{plugin}: logged in as {account}"),
                    None => format!("{plugin}: logged in"),
                }
            }
            AuthAction::Logout => {
                process.auth_logout().await?;
                format!("{plugin}: logged out")
            }
            AuthAction::Whoami => {
                let AuthResult { account } = process.auth_whoami().await?;
                match account {
                    Some(account) => format!("{plugin}: authenticated as {account}"),
                    None => format!("{plugin}: authenticated"),
                }
            }
        };
        Ok::<_, anyhow::Error>(message)
    }
    .await;
    let _ = process.shutdown().await;
    print_success(style, &result?);
    Ok(())
}
