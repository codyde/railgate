//! `railgate reset`: clear the config, optionally destroying provider
//! deployments first.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use railgate_plugin::host::{find_plugin, PluginProcess, PluginUi};
use railgate_plugin::types::{
    Capability, ProviderRefParams, RpcError, UiConfirmParams, UiConfirmResult, UiOpenUrlParams,
    UiPromptParams, UiPromptResult, UiSelectParams, UiSelectResult,
};

use crate::config;
use crate::pluginui::TerminalUi;
use crate::pluginutil::{ensure_authenticated, require_capability, spawn_initialized};
use crate::ui::{print_info, print_success, Style};

/// `reset --yes`: auto-confirm the provider plugin's destructive prompt while
/// delegating everything else to the normal terminal UI.
struct ConfirmUi {
    inner: TerminalUi,
}

#[async_trait]
impl PluginUi for ConfirmUi {
    async fn prompt(&self, params: UiPromptParams) -> Result<UiPromptResult, RpcError> {
        self.inner.prompt(params).await
    }
    async fn confirm(&self, _params: UiConfirmParams) -> Result<UiConfirmResult, RpcError> {
        Ok(UiConfirmResult { value: true })
    }
    async fn select(&self, params: UiSelectParams) -> Result<UiSelectResult, RpcError> {
        self.inner.select(params).await
    }
    async fn open_url(&self, params: UiOpenUrlParams) -> Result<(), RpcError> {
        self.inner.open_url(params).await
    }
}

pub async fn run(style: Style, yes: bool) -> Result<()> {
    let config = config::load()?;
    let path = config::config_path()?;
    if !path.exists() {
        print_info(
            style,
            &format!("no config found at {} — nothing to reset", path.display()),
        );
        return Ok(());
    }

    let confirmed = if yes {
        true
    } else {
        cliclack::confirm(format!("Clear the railgate config at {}?", path.display()))
            .initial_value(false)
            .interact()
            .context("cancelled")?
    };
    if !confirmed {
        print_info(style, "cancelled");
        return Ok(());
    }

    // Destroy provider deployments before dropping the provider_ref that
    // identifies them. Abort if a destroy fails so the user can retry.
    for (name, relay) in &config.relays {
        let (Some(provider), Some(provider_ref)) =
            (relay.provider.as_deref(), relay.provider_ref.as_ref())
        else {
            continue;
        };
        if find_plugin(provider).is_none() {
            print_info(
                style,
                &format!(
                    "provider plugin railgate-{provider} is not installed; relay {name:?} was not destroyed"
                ),
            );
            continue;
        }
        let destroy = if yes {
            true
        } else {
            cliclack::confirm(format!(
                "Also destroy relay {name:?} on {provider}? This deletes the deployment."
            ))
            .initial_value(false)
            .interact()
            .context("cancelled")?
        };
        if !destroy {
            continue;
        }

        let (process, info) = if yes {
            let path = find_plugin(provider).expect("plugin existence checked");
            let ui: Arc<dyn PluginUi> = Arc::new(ConfirmUi {
                inner: TerminalUi::new(style),
            });
            let process = PluginProcess::spawn(&path, ui).await?;
            let info = process.initialize().await?;
            (process, info)
        } else {
            spawn_initialized(provider, style).await?
        };
        let result = async {
            require_capability(&info, Capability::Deploy, "deploy/destroy")?;
            ensure_authenticated(&process, &info).await?;
            let spinner = cliclack::spinner();
            spinner.start(format!("Destroying relay {name:?}"));
            match process
                .deploy_destroy(ProviderRefParams {
                    provider_ref: provider_ref.clone(),
                })
                .await
            {
                Ok(()) => {
                    spinner.stop("Relay destroyed");
                    print_success(style, &format!("destroyed relay {name:?} on {provider}"));
                    Ok(())
                }
                Err(err) => {
                    spinner.error("Could not destroy the relay");
                    Err(anyhow::anyhow!("{err}"))
                }
            }
        }
        .await;
        let _ = process.shutdown().await;
        result?;
    }

    config::clear()?;
    print_success(style, &format!("cleared {}", path.display()));
    print_info(style, "run `railgate setup` to start fresh");
    Ok(())
}
