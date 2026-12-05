//! `railgate connect` target/listener parsing and provider target resolution.

use std::net::SocketAddr;

use anyhow::{bail, Result};
use railgate_plugin::types::{Capability, TargetsResolveParams};

use crate::config::ResolvedRelay;
use crate::pluginutil::{ensure_authenticated, require_capability, spawn_initialized};
use crate::project::validate_host_port;
use crate::ui::Style;

/// Parse the local `-l/--listen` address. Bare ports bind on 127.0.0.1;
/// `localhost:port` is accepted as a convenience.
pub fn parse_listen(input: &str) -> Result<SocketAddr> {
    let input = input.trim();
    if input.is_empty() {
        bail!("listen address must not be empty (e.g. 127.0.0.1:5432)");
    }
    if input.chars().all(|c| c.is_ascii_digit()) {
        return format!("127.0.0.1:{input}")
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid listen port {input:?}"));
    }
    if let Ok(addr) = input.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Some(port) = input.strip_prefix("localhost:") {
        return format!("127.0.0.1:{port}")
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid listen address {input:?}"));
    }
    bail!("invalid listen address {input:?}; expected something like 127.0.0.1:5432")
}

/// How to interpret a `connect` target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectTarget {
    /// Direct `host:port`, dialable from the relay.
    Direct { address: String },
    /// A provider URI, e.g. `railway://service:5432`.
    Provider { uri: String, scheme: String },
}

/// `host:port`, `tcp://host:port`, or a provider URI such as
/// `railway://service:5432`.
pub fn classify_target(input: &str) -> Result<ConnectTarget> {
    let input = input.trim();
    if input.is_empty() {
        bail!("connect target must not be empty");
    }
    match input.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.trim().to_ascii_lowercase();
            if scheme.is_empty() {
                bail!("invalid connect target {input:?}");
            }
            if scheme == "tcp" {
                validate_host_port(rest)?;
                Ok(ConnectTarget::Direct {
                    address: rest.to_owned(),
                })
            } else {
                if rest.trim().is_empty() {
                    bail!("provider URI {input:?} has no target");
                }
                Ok(ConnectTarget::Provider {
                    uri: input.to_owned(),
                    scheme,
                })
            }
        }
        None => {
            validate_host_port(input)?;
            Ok(ConnectTarget::Direct {
                address: input.to_owned(),
            })
        }
    }
}

/// A target after provider resolution.
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    /// Address the relay should dial.
    pub address: String,
    /// What to show the user (the original URI/host:port).
    pub display: String,
}

/// Resolve a target, asking the relay's provider plugin for provider URIs.
pub async fn resolve_target(
    relay: &ResolvedRelay,
    input: &str,
    style: Style,
) -> Result<ResolvedTarget> {
    let target = classify_target(input)?;
    let display = input.trim().to_owned();
    match target {
        ConnectTarget::Direct { address } => Ok(ResolvedTarget { address, display }),
        ConnectTarget::Provider { uri, scheme } => {
            let Some(provider) = relay.provider.clone() else {
                bail!(
                    "`{uri}` needs a relay configured with a provider plugin.\n  \
                     Run `railgate setup --provider {scheme}`, or pass a host:port target \
                     that the relay can dial."
                );
            };
            let Some(provider_ref) = relay.provider_ref.clone() else {
                bail!(
                    "relay {:?} has a provider ({provider}) but no provider_ref in the config.\n  \
                     Re-run `railgate setup --provider {provider}` to refresh it.",
                    relay.name
                );
            };
            let (process, info) = spawn_initialized(&provider, style).await?;
            let result = async {
                require_capability(&info, Capability::Targets, "targets/resolve")?;
                ensure_authenticated(&process, &info).await?;
                let resolved = process
                    .targets_resolve(TargetsResolveParams {
                        provider_ref,
                        uri: uri.clone(),
                    })
                    .await?;
                validate_host_port(&resolved.address)?;
                Ok::<_, anyhow::Error>(resolved)
            }
            .await;
            let _ = process.shutdown().await;
            let resolved = result?;
            Ok(ResolvedTarget {
                address: resolved.address,
                display,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_port_binds_localhost() {
        assert_eq!(
            parse_listen("5432").unwrap(),
            "127.0.0.1:5432".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_listen("localhost:5432").unwrap(),
            "127.0.0.1:5432".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_listen("[::1]:5432").unwrap(),
            "[::1]:5432".parse::<SocketAddr>().unwrap()
        );
    }

    #[test]
    fn invalid_listen_is_rejected() {
        assert!(parse_listen("").is_err());
        assert!(parse_listen("nope").is_err());
        assert!(parse_listen("127.0.0.1:not-a-port").is_err());
    }

    #[test]
    fn classifies_direct_and_provider_targets() {
        assert_eq!(
            classify_target("localhost:5432").unwrap(),
            ConnectTarget::Direct {
                address: "localhost:5432".into()
            }
        );
        assert_eq!(
            classify_target("tcp://db.internal:5432").unwrap(),
            ConnectTarget::Direct {
                address: "db.internal:5432".into()
            }
        );
        assert_eq!(
            classify_target("railway://postgres:5432").unwrap(),
            ConnectTarget::Provider {
                uri: "railway://postgres:5432".into(),
                scheme: "railway".into()
            }
        );
        assert!(classify_target("localhost").is_err());
        assert!(classify_target("").is_err());
    }
}
