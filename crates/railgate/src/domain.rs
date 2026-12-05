//! `railgate domain add|status|remove`.
//!
//! Hosting and DNS are separate plugins: `domains/*` on the relay's provider
//! plugin returns the records a domain needs; an optional `dns`-capable plugin
//! applies those records to the right zone, after which the hosting plugin is
//! polled for the domain/certificate state.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use railgate_plugin::host::{list_plugins, NoopUi, PluginProcess};
use railgate_plugin::types::{
    Capability, DnsRecord, DnsRecordsUpsertParams, DnsZone, DomainAddParams, InitializeResult,
    ProviderRefParams,
};
use serde_json::Value;

use crate::config::{self, ResolvedRelay};
use crate::pluginutil::{ensure_authenticated, require_capability, spawn_initialized};
use crate::ui::{print_info, print_success, print_table, print_warning, Style};

const STATUS_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const STATUS_POLL: Duration = Duration::from_secs(5);

/// Domain after wildcard normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedDomain {
    /// `*.tunnels.example.com` (what the provider registers).
    pub domain: String,
    /// `tunnels.example.com` (what the relay uses as BASE_DOMAIN).
    pub base: String,
    /// True when the leading `*.` was added by us.
    pub prefixed: bool,
}

/// Accept a bare domain or wildcard, with/without scheme or trailing slash.
pub fn normalize_domain(input: &str) -> Result<NormalizedDomain> {
    let mut raw = input.trim().to_ascii_lowercase();
    if let Some((_, rest)) = raw.split_once("://") {
        raw = rest.to_owned();
    }
    raw = raw
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_owned();

    let (base, prefixed) = if let Some(base) = raw.strip_prefix("*.") {
        (base.to_owned(), false)
    } else if raw.starts_with('*') {
        bail!("{input:?} is not a valid domain");
    } else {
        (raw.clone(), true)
    };

    if !is_valid_domain(&base) {
        bail!("{input:?} is not a valid domain");
    }
    if base.split('.').count() < 2 {
        bail!("{input:?} needs at least two labels (e.g. tunnels.example.com)");
    }
    Ok(NormalizedDomain {
        domain: format!("*.{base}"),
        base,
        prefixed,
    })
}

fn is_valid_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        })
}

/// Pick the longest configured DNS zone that is a suffix of `domain`.
pub fn select_zone<'a>(zones: &'a [DnsZone], domain: &str) -> Option<&'a DnsZone> {
    let domain = domain
        .trim()
        .trim_end_matches('.')
        .trim_start_matches("*.")
        .to_ascii_lowercase();
    zones
        .iter()
        .filter(|zone| {
            let name = zone.name.trim_end_matches('.').to_ascii_lowercase();
            !name.is_empty() && (domain == name || domain.ends_with(&format!(".{name}")))
        })
        .max_by_key(|zone| zone.name.trim_end_matches('.').len())
}

pub async fn add(
    style: Style,
    flags: &config::ResolveFlags,
    domain: Option<String>,
    dns: Option<String>,
) -> Result<()> {
    let relay = config::resolve(flags)?;
    let (provider, info, process, provider_ref) = open_provider(&relay, style).await?;

    let result = async {
        let input = match domain {
            Some(domain) => domain,
            None => prompt_domain()?,
        };
        let normalized = normalize_domain(&input)?;
        if normalized.prefixed {
            print_info(
                style,
                &format!(
                    "each tunnel gets its own subdomain, so the domain is registered as a wildcard: {}",
                    normalized.domain
                ),
            );
        }

        let spinner = cliclack::spinner();
        spinner.start(format!(
            "Registering {} with {}",
            normalized.domain, info.display_name
        ));
        let added = process
            .domains_add(DomainAddParams {
                provider_ref: provider_ref.clone(),
                domain: normalized.domain.clone(),
            })
            .await;
        let added = match added {
            Ok(added) => {
                spinner.stop(format!("Registered {}", normalized.domain));
                added
            }
            Err(err) => {
                spinner.error("Domain registration failed");
                return Err(anyhow::anyhow!("{err}"));
            }
        };

        let explicit_dns = dns.is_some();
        let dns_plugin = match dns {
            Some(name) => Some(name),
            None => choose_dns_plugin(style).await?,
        };

        match dns_plugin {
            Some(plugin) => {
                match apply_records(style, &plugin, &normalized, &added.records).await {
                    Ok(true) => {}
                    Ok(false) => {
                        print_records(style, &added.records);
                        if explicit_dns {
                            bail!(
                                "DNS plugin {plugin:?} has no zone covering {}; add the records above manually",
                                normalized.base
                            );
                        }
                        return Ok(());
                    }
                    Err(err) => {
                        print_warning(style, &format!("DNS plugin {plugin:?} failed: {err}"));
                        print_records(style, &added.records);
                        if explicit_dns {
                            return Err(anyhow::anyhow!(
                                "could not apply DNS records with {plugin:?}: {err}"
                            ));
                        }
                        return Ok(());
                    }
                }
            }
            None => {
                println!();
                println!(
                    "  {}",
                    style.bold(&format!(
                        "Add these DNS records to {}",
                        normalized.base
                    ))
                );
                print_records(style, &added.records);
                println!();
                print_info(
                    style,
                    "tip: `railgate domain add --dns cloudflare` can apply these for you, then `railgate domain status` follows progress",
                );
                return Ok(());
            }
        }

        println!();
        wait_for_domain(style, &process, &provider_ref, &normalized).await
    }
    .await;

    let _ = process.shutdown().await;
    let _ = provider;
    result
}

pub async fn status(style: Style, flags: &config::ResolveFlags) -> Result<()> {
    let relay = config::resolve(flags)?;
    let (_provider, _info, process, provider_ref) = open_provider(&relay, style).await?;
    let result = async {
        let status = process
            .domains_status(ProviderRefParams { provider_ref })
            .await?;
        println!(
            "  {}  {}",
            status.domain.as_deref().unwrap_or("custom domain"),
            style.bold(&status.state)
        );
        if let Some(records) = status
            .records
            .as_deref()
            .filter(|records| !records.is_empty())
        {
            println!();
            print_records(style, records);
        }
        Ok(())
    }
    .await;
    let _ = process.shutdown().await;
    result
}

pub async fn remove(style: Style, flags: &config::ResolveFlags) -> Result<()> {
    let relay = config::resolve(flags)?;
    let (_provider, _info, process, provider_ref) = open_provider(&relay, style).await?;
    let result = async {
        let confirmed = cliclack::confirm("Remove the custom domain from the relay?")
            .initial_value(false)
            .interact()
            .context("cancelled")?;
        if !confirmed {
            print_info(style, "cancelled");
            return Ok(());
        }
        let spinner = cliclack::spinner();
        spinner.start("Removing custom domain");
        match process
            .domains_remove(ProviderRefParams { provider_ref })
            .await
        {
            Ok(status) => {
                spinner.stop(format!(
                    "Removed {}",
                    status.domain.as_deref().unwrap_or("custom domain")
                ));
                Ok(())
            }
            Err(err) => {
                spinner.error("Domain removal failed");
                Err(anyhow::anyhow!("{err}"))
            }
        }
    }
    .await;
    let _ = process.shutdown().await;
    result
}

async fn open_provider(
    relay: &ResolvedRelay,
    style: Style,
) -> Result<(String, InitializeResult, PluginProcess, Value)> {
    let Some(provider) = relay.provider.clone() else {
        bail!(
            "`railgate domain` needs a relay deployed through a provider plugin.\n  \
             This relay was configured manually; bind the domain in your hosting \
             dashboard,\n  then update the relay's BASE_DOMAIN and re-run \
             `railgate setup --manual`."
        );
    };
    let Some(provider_ref) = relay.provider_ref.clone() else {
        bail!(
            "relay {:?} has a provider ({provider}) but no provider_ref in the config.\n  \
             Re-run `railgate setup --provider {provider}` to refresh it.",
            relay.name
        );
    };
    crate::plugin_cmd::ensure_plugin_installed(&provider, style).await?;
    let (process, info) = spawn_initialized(&provider, style).await?;
    let result = async {
        require_capability(&info, Capability::Domains, "domains/*")?;
        ensure_authenticated(&process, &info).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    match result {
        Ok(()) => Ok((provider, info, process, provider_ref)),
        Err(err) => {
            let _ = process.shutdown().await;
            Err(err)
        }
    }
}

fn prompt_domain() -> Result<String> {
    cliclack::input("Wildcard domain for your tunnels")
        .placeholder("*.tunnels.example.com")
        .required(true)
        .interact::<String>()
        .context("cancelled")
}

/// Discover installed DNS plugins, let the user pick one.
async fn choose_dns_plugin(style: Style) -> Result<Option<String>> {
    if !crate::ui::stdout_is_tty() || !crate::ui::stderr_is_tty() {
        return Ok(None);
    }

    let mut candidates: Vec<(String, String)> = Vec::new();
    for plugin in list_plugins() {
        let ui: Arc<dyn railgate_plugin::PluginUi> = Arc::new(NoopUi);
        let path = plugin.path.clone();
        let result = tokio::time::timeout(Duration::from_secs(5), async move {
            let process = PluginProcess::spawn(&path, ui).await?;
            let info = process.initialize().await?;
            let _ = process.shutdown().await;
            Ok::<_, railgate_plugin::PluginError>(info)
        })
        .await;
        if let Ok(Ok(info)) = result {
            if info.supports(Capability::Dns) {
                candidates.push((info.name, info.display_name));
            }
        }
    }
    if candidates.is_empty() {
        print_info(
            style,
            "no DNS plugin found; install one (railgate-cloudflare / railgate-namecheap) or add the records manually",
        );
        return Ok(None);
    }

    let mut prompt = cliclack::select::<String>("Apply these records with which DNS plugin?").item(
        String::new(),
        "Don't apply — just print the records",
        "",
    );
    for (name, display) in candidates {
        prompt = prompt.item(name, display, "");
    }
    let choice = prompt.interact().context("cancelled")?;
    Ok((!choice.is_empty()).then_some(choice))
}

/// Upsert records through a DNS plugin. Returns false when no zone matched.
async fn apply_records(
    style: Style,
    plugin: &str,
    domain: &NormalizedDomain,
    records: &[DnsRecord],
) -> Result<bool> {
    crate::plugin_cmd::ensure_plugin_installed(plugin, style).await?;
    let (process, info) = spawn_initialized(plugin, style).await?;
    let result = async {
        require_capability(&info, Capability::Dns, "dns/*")?;
        ensure_authenticated(&process, &info).await?;
        let zones = process.dns_zones().await?;
        let Some(zone) = select_zone(&zones.zones, &domain.base) else {
            print_warning(
                style,
                &format!(
                    "{} has no zone that covers {}; add the records manually",
                    plugin, domain.base
                ),
            );
            return Ok(false);
        };
        let spinner = cliclack::spinner();
        spinner.start(format!("Applying records in {}", zone.name));
        let upserted = process
            .dns_records_upsert(DnsRecordsUpsertParams {
                zone: zone.name.clone(),
                records: records.to_vec(),
            })
            .await;
        match upserted {
            Ok(result) => {
                spinner.stop(format!(
                    "Upserted {} DNS record(s) in {}",
                    result.records.len(),
                    zone.name
                ));
                print_success(style, "DNS records applied");
                Ok(true)
            }
            Err(err) => {
                spinner.error("DNS upsert failed");
                Err(anyhow::anyhow!("{err}"))
            }
        }
    }
    .await;
    let _ = process.shutdown().await;
    result
}

async fn wait_for_domain(
    style: Style,
    process: &PluginProcess,
    provider_ref: &Value,
    domain: &NormalizedDomain,
) -> Result<()> {
    let spinner = cliclack::spinner();
    spinner.start("Waiting for the domain to become active (Ctrl+C is safe)");
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        let status = match process
            .domains_status(ProviderRefParams {
                provider_ref: provider_ref.clone(),
            })
            .await
        {
            Ok(status) => status,
            Err(err) => {
                spinner.error("Could not check domain status");
                return Err(anyhow::anyhow!("{err}"));
            }
        };
        let state = status.state.to_ascii_lowercase();
        spinner.set_message(format!("Domain {} is {state}", domain.domain));
        if matches!(state.as_str(), "active" | "ready" | "verified") {
            spinner.stop(format!("{} is active", domain.domain));
            print_success(
                style,
                &format!("Tunnels can now use https://<name>.{}", domain.base),
            );
            return Ok(());
        }
        if matches!(state.as_str(), "failed" | "error") {
            spinner.error(format!("Domain {} failed", domain.domain));
            bail!("the provider reported the domain as {state}");
        }
        if Instant::now() >= deadline {
            spinner.stop("Still waiting for DNS");
            print_info(
                style,
                "DNS changes can take minutes to hours. Your domain is registered; finish later with `railgate domain status`.",
            );
            return Ok(());
        }

        tokio::select! {
            _ = &mut ctrl_c => {
                spinner.stop("Stopped waiting");
                print_info(style, "resume with `railgate domain status`");
                return Ok(());
            }
            _ = tokio::time::sleep(STATUS_POLL) => {}
        }
    }
}

fn print_records(style: Style, records: &[DnsRecord]) {
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|record| {
            vec![
                record.r#type.clone(),
                record.name.clone(),
                record.value.clone(),
            ]
        })
        .collect();
    print_table(style, 2, &["TYPE", "NAME", "VALUE"], &rows);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str) -> DnsZone {
        DnsZone {
            id: name.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn normalizes_bare_and_wildcard_domains() {
        let bare = normalize_domain("tunnels.example.com").unwrap();
        assert_eq!(bare.domain, "*.tunnels.example.com");
        assert_eq!(bare.base, "tunnels.example.com");
        assert!(bare.prefixed);

        let wildcard = normalize_domain("https://*.Tunnels.Example.com/").unwrap();
        assert_eq!(wildcard.domain, "*.tunnels.example.com");
        assert!(!wildcard.prefixed);

        assert!(normalize_domain("*bad.example.com").is_err());
        assert!(normalize_domain("localhost").is_err());
        assert!(normalize_domain("-bad.example.com").is_err());
    }

    #[test]
    fn picks_the_longest_matching_zone() {
        let zones = [
            zone("example.com"),
            zone("tunnels.example.com"),
            zone("other.example.net"),
            zone("sub.tunnels.example.com"),
        ];
        assert_eq!(
            select_zone(&zones, "*.tunnels.example.com").unwrap().name,
            "tunnels.example.com"
        );
        assert_eq!(
            select_zone(&zones, "*.deep.tunnels.example.com")
                .unwrap()
                .name,
            "tunnels.example.com"
        );
        assert_eq!(
            select_zone(&zones, "*.www.example.com").unwrap().name,
            "example.com"
        );
        assert!(select_zone(&zones, "*.unrelated.test").is_none());
    }

    #[test]
    fn zone_match_requires_a_label_boundary() {
        let zones = [zone("example.com")];
        assert!(select_zone(&zones, "*.notexample.com").is_none());
        assert_eq!(
            select_zone(&zones, "*.example.com.").unwrap().name,
            "example.com"
        );
    }
}
