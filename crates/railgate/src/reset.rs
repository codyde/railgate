//! `railgate reset`: clear the config, optionally destroying provider
//! deployments first.

use anyhow::{Context, Result};
use railgate_plugin::host::find_plugin;
use railgate_plugin::types::{Capability, ProviderRefParams};

use crate::config;
use crate::pluginutil::{ensure_authenticated, require_capability, spawn_initialized};
use crate::ui::{print_info, print_success, Style};

pub async fn run(style: Style) -> Result<()> {
    let config = config::load()?;
    let path = config::config_path()?;
    if !path.exists() {
        print_info(
            style,
            &format!("no config found at {} — nothing to reset", path.display()),
        );
        return Ok(());
    }

    let confirmed = cliclack::confirm(format!("Clear the railgate config at {}?", path.display()))
        .initial_value(false)
        .interact()
        .context("cancelled")?;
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
        let destroy = cliclack::confirm(format!(
            "Also destroy relay {name:?} on {provider}? This deletes the deployment."
        ))
        .initial_value(false)
        .interact()
        .context("cancelled")?;
        if !destroy {
            continue;
        }

        let (process, info) = spawn_initialized(provider, style).await?;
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
