//! `railgate setup`: manual relay connection or provider-plugin deployment.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use railgate_plugin::types::{Capability, DeployApplyParams};
use rand::RngCore;

use crate::config::{self, RelayConfig, CONFIG_VERSION};
use crate::pluginutil::{ensure_authenticated, require_capability, spawn_initialized};
use crate::relay_http::verify_relay;
use crate::relay_url::normalize_relay_url;
use crate::ui::{print_fatal, print_info, print_warning, Style};

/// Shown when `setup --manual` finds a v0.6 (protocol 2) relay. The Rust
/// client only speaks protocol 3, so this is not a warning: tunnelling cannot
/// work against that relay.
pub const LEGACY_RELAY_MESSAGE: &str = "This relay runs railgate v0.6 (protocol 2). The v2 CLI needs a v2 relay — upgrade the relay (see docs/v2/MIGRATING.md) or keep using `npx railgate@0.6`.";

#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    /// Prompt for a relay URL and token instead of deploying via a provider.
    pub manual: bool,
    /// Hosting provider plugin (defaults to `railway`).
    pub provider: Option<String>,
    /// Relay config entry name (`--name`).
    pub name: Option<String>,
    /// Global `--relay-name`; accepted as an alias for `--name`.
    pub relay_name: Option<String>,
    /// Railway project name (defaults to `railgate`).
    pub project_name: Option<String>,
    /// Railway workspace id (or `RAILGATE_RAILWAY_WORKSPACE`).
    pub workspace: Option<String>,
    /// Pin a relay image for provider deploys.
    pub image: Option<String>,
    /// Non-interactive mode (no prompts beyond provider auth).
    pub yes: bool,
}

/// `--name` wins over the global `--relay-name`; both default to `default`.
pub fn resolve_name(name: Option<&str>, relay_name: Option<&str>) -> Result<String> {
    let name = match name {
        Some(name) => name,
        None => relay_name.unwrap_or("default"),
    };
    if name.trim().is_empty() {
        bail!("relay name must not be empty");
    }
    Ok(name.to_owned())
}

pub async fn run(options: SetupOptions, style: Style) -> Result<()> {
    let name = resolve_name(options.name.as_deref(), options.relay_name.as_deref())?;
    if options.manual {
        run_manual(&name, style).await
    } else {
        let provider = options
            .provider
            .clone()
            .unwrap_or_else(|| "railway".to_owned());
        run_provider(&name, &provider, &options, style).await
    }
}

fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    format!(
        "rg_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

async fn run_manual(name: &str, style: Style) -> Result<()> {
    let _ = cliclack::intro("railgate setup (manual)");

    let url = prompt_text(
        "Relay URL",
        "https://relay.example.com  or  http://localhost:3000",
    )?;
    let token = prompt_secret("Relay token (press enter if the relay runs in open mode)")?;
    let token = (!token.trim().is_empty()).then(|| token.trim().to_owned());

    let normalized = normalize_relay_url(&url)?;
    let verified = verify_with_spinner(
        &normalized.http_url,
        token.as_deref(),
        Duration::from_secs(10),
        style,
    )
    .await?;

    let whoami = verified.whoami;
    if verified.legacy {
        print_fatal(style, LEGACY_RELAY_MESSAGE, &[]);
        let save = cliclack::confirm(
            "Save this legacy relay anyway? Tunnel commands will fail until the relay is upgraded.",
        )
        .initial_value(false)
        .interact()
        .context("setup cancelled")?;
        if !save {
            print_info(style, "legacy relay not saved");
            return Ok(());
        }
        print_warning(
            style,
            "saving the legacy relay; `railgate http/tcp/connect/up` will not work against it",
        );
    }

    let relay = RelayConfig {
        url: normalized.ws_url,
        token,
        base_domain: whoami.base_domain.clone(),
        protocol: whoami.protocol.clone(),
        protocol_version: whoami.best_protocol_version(),
        provider: None,
        provider_ref: None,
        extra: Default::default(),
    };
    let path = save_relay(name, relay)?;
    let _ = cliclack::outro(format!(
        "Saved to {}\n\nTry it: railgate http 3000",
        path.display()
    ));
    Ok(())
}

async fn run_provider(
    name: &str,
    provider: &str,
    options: &SetupOptions,
    style: Style,
) -> Result<()> {
    if !options.yes {
        let _ = cliclack::intro(format!("railgate setup ({provider})"));
    }

    let token = generate_token();
    let _ = cliclack::note(
        "Generated token",
        format!(
            "{token}\n\nThis token is set as RAILGATE_TOKEN on your relay and saved \
             locally.\nTreat it like a password — anyone with it can register tunnels."
        ),
    );

    crate::plugin_cmd::ensure_plugin_installed(provider, style).await?;
    let (process, info) = spawn_initialized(provider, style).await?;
    let result = async {
        require_capability(&info, Capability::Deploy, "deploy/apply")?;
        ensure_authenticated(&process, &info).await?;

        let spinner = cliclack::spinner();
        spinner.start(format!("Deploying a relay with {}", info.display_name));
        let workspace = options
            .workspace
            .clone()
            .or_else(|| std::env::var("RAILGATE_RAILWAY_WORKSPACE").ok())
            .filter(|value| !value.trim().is_empty());
        let settings = if options.image.is_some() || workspace.is_some() {
            Some(serde_json::json!({
                "image": options.image,
                "workspace_id": workspace,
            }))
        } else {
            None
        };
        let project_name = options
            .project_name
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "railgate".to_owned());
        let deployed = process
            .deploy_apply(DeployApplyParams {
                name: Some(project_name),
                token: token.clone(),
                settings,
            })
            .await;
        let deployed = match deployed {
            Ok(deployed) => {
                spinner.stop("Relay deployment requested");
                deployed
            }
            Err(err) => {
                spinner.error("Relay deployment failed");
                return Err(anyhow::anyhow!("{err}"));
            }
        };

        let normalized = normalize_relay_url(&deployed.relay.url)?;
        println!();
        let verified = verify_with_spinner(
            &normalized.http_url,
            Some(&token),
            Duration::from_secs(120),
            style,
        )
        .await?;
        if verified.legacy {
            print_warning(
                style,
                "the deployed relay only speaks protocol v2; expected protocol 3.",
            );
        }

        let base_domain = (!deployed.relay.base_domain.is_empty())
            .then(|| deployed.relay.base_domain.clone())
            .or_else(|| verified.whoami.base_domain.clone());
        let relay = RelayConfig {
            url: normalized.ws_url,
            token: Some(token),
            base_domain,
            protocol: Some(deployed.relay.protocol.clone()),
            protocol_version: verified.whoami.best_protocol_version(),
            provider: Some(provider.to_owned()),
            provider_ref: Some(deployed.provider_ref),
            extra: Default::default(),
        };
        Ok::<_, anyhow::Error>(relay)
    }
    .await;
    let _ = process.shutdown().await;

    let relay = result?;
    let path = save_relay(name, relay)?;
    let _ = cliclack::outro(format!(
        "Saved to {}\n\nTry it: railgate http 3000\nCheck it: railgate status",
        path.display()
    ));
    Ok(())
}

async fn verify_with_spinner(
    http_url: &str,
    token: Option<&str>,
    max_wait: Duration,
    style: Style,
) -> Result<crate::relay_http::VerifiedRelay> {
    let spinner = cliclack::spinner();
    spinner.start(format!("Verifying relay at {http_url}"));
    match verify_relay(http_url, token, max_wait).await {
        Ok(verified) => {
            let label = verified
                .whoami
                .base_domain
                .as_deref()
                .unwrap_or(http_url)
                .to_owned();
            spinner.stop(format!("Relay is live at {label}"));
            Ok(verified)
        }
        Err(err) => {
            spinner.error("Relay verification failed");
            let hint = if token.is_some() {
                "Check that the relay finished deploying and RAILGATE_TOKEN matches."
            } else {
                "Check the URL and that the relay is reachable."
            };
            eprintln!("    {}", style.dim(hint));
            Err(err)
        }
    }
}

fn prompt_text(message: &str, placeholder: &str) -> Result<String> {
    cliclack::input(message)
        .placeholder(placeholder)
        .required(true)
        .interact::<String>()
        .context("setup cancelled")
        .map(|value| value.trim().to_owned())
}

fn prompt_secret(message: &str) -> Result<String> {
    cliclack::password(message)
        .allow_empty()
        .interact()
        .context("setup cancelled")
}

fn save_relay(name: &str, relay: RelayConfig) -> Result<PathBuf> {
    let mut config = config::load()?;
    config.version = CONFIG_VERSION;
    config.default_relay = name.to_owned();
    config.relays.insert(name.to_owned(), relay);
    config::save(&config)?;
    config::config_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_flag_wins_over_relay_name_alias() {
        assert_eq!(resolve_name(Some("work"), Some("other")).unwrap(), "work");
        assert_eq!(resolve_name(None, Some("other")).unwrap(), "other");
        assert_eq!(resolve_name(None, None).unwrap(), "default");
        assert!(resolve_name(Some("   "), None).is_err());
    }

    #[test]
    fn legacy_message_is_explicit_and_exact() {
        assert!(LEGACY_RELAY_MESSAGE.contains("railgate v0.6 (protocol 2)"));
        assert!(LEGACY_RELAY_MESSAGE.contains("needs a v2 relay"));
        assert!(LEGACY_RELAY_MESSAGE.contains("docs/v2/MIGRATING.md"));
        assert!(LEGACY_RELAY_MESSAGE.contains("npx railgate@0.6"));
    }
}
