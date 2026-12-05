//! `railgate status`: health, version and active tunnels for every relay in the
//! config.

use std::time::Duration;

use anyhow::{bail, Result};

use crate::config;
use crate::relay_http::RelayHttp;
use crate::ui::{print_table, Style};

/// Returns true when every relay checked out healthy.
pub async fn run(style: Style, relay_name: Option<String>) -> Result<bool> {
    let config = config::load()?;
    if config.relays.is_empty() {
        bail!(
            "no relays are configured. Run `railgate setup` first (config: {}).",
            config::config_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "<unknown>".to_owned())
        );
    }

    let selected: Vec<(String, config::RelayConfig)> = match relay_name {
        Some(name) => match config.relays.get(&name) {
            Some(relay) => vec![(name, relay.clone())],
            None => bail!(
                "no relay named {name:?}; configured relays: {}",
                config.relays.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        },
        None => config
            .relays
            .iter()
            .map(|(name, relay)| (name.clone(), relay.clone()))
            .collect(),
    };

    let mut healthy = 0usize;
    for (index, (name, relay)) in selected.iter().enumerate() {
        if index > 0 {
            println!();
        }
        let http_url = match crate::relay_url::normalize_relay_url(&relay.url) {
            Ok(relay) => relay.http_url,
            Err(err) => {
                println!("  {}  {}", style.bold(name), style.red("invalid URL"));
                println!("    {}", style.dim(&format!("{err}")));
                continue;
            }
        };
        println!("  {}  {}", style.bold(name), style.dim(&http_url));

        let client = match RelayHttp::new(&http_url, relay.token.as_deref()) {
            Ok(client) => client,
            Err(err) => {
                println!("    {}", style.red(&format!("✗ {err}")));
                continue;
            }
        };

        match client.whoami(Duration::from_secs(5)).await {
            Ok(whoami) => {
                healthy += 1;
                let version = whoami.version.as_deref().unwrap_or("-");
                let protocol = whoami
                    .best_protocol_version()
                    .map(|version| version.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                let auth = if whoami.open_mode {
                    "open mode"
                } else {
                    "token auth"
                };
                println!(
                    "    {}  version {}  protocol {}  {}",
                    style.green("✓ healthy"),
                    version,
                    protocol,
                    style.dim(auth)
                );

                match client.tunnels(Duration::from_secs(5)).await {
                    Ok(list) if list.active.is_empty() => {
                        println!("    {}", style.dim("no active tunnels"));
                    }
                    Ok(list) => {
                        let rows: Vec<Vec<String>> = list
                            .active
                            .iter()
                            .map(|tunnel| {
                                vec![
                                    display_or_dash(&tunnel.subdomain),
                                    display_or_dash(&tunnel.url),
                                    tunnel.request_count.to_string(),
                                    display_or_dash(&tunnel.client_ip),
                                ]
                            })
                            .collect();
                        println!();
                        print_table(style, 4, &["NAME", "URL", "REQUESTS", "CLIENT"], &rows);
                    }
                    Err(err) => {
                        println!(
                            "    {}",
                            style.yellow(&format!("⚠ could not list tunnels: {err}"))
                        );
                    }
                }
            }
            Err(err) => {
                println!("    {}", style.red(&format!("✗ unreachable: {err}")));
            }
        }
    }

    Ok(healthy == selected.len())
}

fn display_or_dash(value: &str) -> String {
    if value.trim().is_empty() {
        "-".to_owned()
    } else {
        value.to_owned()
    }
}
