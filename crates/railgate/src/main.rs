//! The `railgate` CLI: one binary that wires the client, plugin host and
//! (feature-gated) relay together.

mod auth;
mod config;
mod connect;
mod domain;
mod plugin_cmd;
mod plugin_manifest;
mod pluginui;
mod pluginutil;
mod project;
mod proxy;
mod relay_http;
mod relay_url;
mod reset;
mod serve;
mod setup;
mod status;
mod tunnel;
mod ui;
mod upgrade;

use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use railgate_client::LocalTunnel;
use railgate_proto::TunnelKind;

use crate::auth::AuthAction;
use crate::tunnel::{ConnectSpec, SessionConfig, SummaryMode};
use crate::ui::Style;

#[derive(Debug, Parser)]
#[command(
    name = "railgate",
    version,
    about = "Expose local services via a public URL through a railgate relay",
    propagate_version = true
)]
struct Cli {
    /// Named relay from the config to use (overrides the default)
    #[arg(long, global = true, value_name = "NAME")]
    relay_name: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a relay (env-configured: PORT, RAILGATE_TOKEN, BASE_DOMAIN, …)
    Serve,

    /// Expose a local HTTP server
    Http {
        /// Local port (3000) or host:port (localhost:3000)
        #[arg(value_name = "PORT_OR_ADDR")]
        local: String,
        /// Request a specific subdomain
        #[arg(short = 's', long, value_name = "NAME")]
        subdomain: Option<String>,
        /// Take the subdomain even if another tunnel currently holds it
        #[arg(short = 'f', long)]
        force: bool,
        /// Host header the relay sends to your local server
        #[arg(long, value_name = "HOST")]
        host_header: Option<String>,
        /// Enable the local traffic inspector (default 127.0.0.1:4040)
        #[arg(
            long,
            num_args = 0..=1,
            default_missing_value = "127.0.0.1:4040",
            value_name = "ADDR"
        )]
        inspect: Option<String>,
        /// Require HTTP basic auth for visitors (user:password)
        #[arg(long, value_name = "USER:PASS")]
        basic_auth: Option<String>,
        /// Allow a visitor IP/CIDR (repeatable)
        #[arg(long, value_name = "CIDR")]
        allow_ip: Vec<String>,
        #[command(flatten)]
        relay: RelayArgs,
        /// Hidden: shorten reconnect attempts (tests/debugging)
        #[arg(long, hide = true)]
        reconnect_attempts: Option<u32>,
        /// Hidden: shorten the reconnect base delay
        #[arg(long, hide = true)]
        reconnect_delay_ms: Option<u64>,
    },

    /// Expose a local TCP service
    Tcp {
        /// Local port (5432) or host:port (localhost:5432)
        #[arg(value_name = "PORT_OR_ADDR")]
        local: String,
        /// Preferred public port on the relay
        #[arg(long, value_name = "PORT")]
        remote_port: Option<u16>,
        /// Allow a visitor IP/CIDR (repeatable)
        #[arg(long, value_name = "CIDR")]
        allow_ip: Vec<String>,
        #[command(flatten)]
        relay: RelayArgs,
        #[arg(long, hide = true)]
        reconnect_attempts: Option<u32>,
        #[arg(long, hide = true)]
        reconnect_delay_ms: Option<u64>,
    },

    /// Run a local SOCKS5/HTTP forward proxy through the relay
    Proxy {
        /// SOCKS5 listener (default 127.0.0.1:1080)
        #[arg(long, value_name = "ADDR")]
        socks5: Option<String>,
        /// HTTP proxy listener, e.g. 127.0.0.1:8080
        #[arg(long, value_name = "ADDR")]
        http: Option<String>,
        /// SOCKS5 username:password authentication
        #[arg(long, value_name = "USER:PASS")]
        proxy_auth: Option<String>,
        /// Allow binding a non-loopback proxy address
        #[arg(long)]
        allow_lan: bool,
        #[command(flatten)]
        relay: RelayArgs,
        #[arg(long, hide = true)]
        reconnect_attempts: Option<u32>,
        #[arg(long, hide = true)]
        reconnect_delay_ms: Option<u64>,
    },

    /// Reach a target from the relay's network (host:port or railway://svc:5432)
    Connect {
        /// Target to reach (host:port or provider URI)
        #[arg(value_name = "TARGET")]
        target: String,
        /// Local address to listen on (e.g. 127.0.0.1:5432)
        #[arg(short = 'l', long, value_name = "ADDR")]
        listen: String,
        #[command(flatten)]
        relay: RelayArgs,
        #[arg(long, hide = true)]
        reconnect_attempts: Option<u32>,
        #[arg(long, hide = true)]
        reconnect_delay_ms: Option<u64>,
    },

    /// Run every tunnel from a project file
    Up {
        /// Project file
        #[arg(short = 'c', long, value_name = "FILE", default_value = "railgate.yml")]
        config: PathBuf,
        #[command(flatten)]
        relay: RelayArgs,
        #[arg(long, hide = true)]
        reconnect_attempts: Option<u32>,
        #[arg(long, hide = true)]
        reconnect_delay_ms: Option<u64>,
    },

    /// Configure railgate by deploying a relay or connecting to an existing one
    Setup {
        /// Enter a relay URL and token directly
        #[arg(long)]
        manual: bool,
        /// Hosting provider plugin (default: railway)
        #[arg(long, value_name = "NAME")]
        provider: Option<String>,
        /// Config entry name for this relay (alias: global --relay-name)
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Railway project name (default: railgate)
        #[arg(long, value_name = "NAME")]
        project_name: Option<String>,
        /// Railway workspace id (or RAILGATE_RAILWAY_WORKSPACE)
        #[arg(long, value_name = "ID")]
        workspace: Option<String>,
        /// Pin the relay image for provider deploys
        #[arg(long, value_name = "IMAGE")]
        image: Option<String>,
        /// Non-interactive setup
        #[arg(long)]
        yes: bool,
    },

    /// Manage provider credentials through a plugin
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },

    /// Show relay health, version and active tunnels
    Status {
        #[command(flatten)]
        relay: RelayArgs,
    },

    /// Bind a custom wildcard domain to your relay
    Domain {
        #[command(subcommand)]
        command: DomainCommand,
    },

    /// Manage provider plugins
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },

    /// Upgrade the CLI, installed plugins and provider-managed relays
    #[command(disable_version_flag = true)]
    Upgrade {
        /// Only report what is available; exit 10 if anything is upgradable
        #[arg(long)]
        check: bool,
        /// Include prerelease releases
        #[arg(long)]
        pre: bool,
        /// Upgrade to (or check) a specific version
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// Do not ask before upgrading relays
        #[arg(long)]
        yes: bool,
        /// Only upgrade the CLI
        #[arg(long)]
        cli: bool,
        /// Only upgrade installed plugins
        #[arg(long)]
        plugins: bool,
        /// Only upgrade relays
        #[arg(long)]
        relays: bool,
        /// Hidden test hook: executable to replace instead of the running one
        #[arg(long, hide = true, value_name = "PATH")]
        exe_path: Option<PathBuf>,
    },

    /// Clear saved config (optionally destroying the relay deployment)
    Reset {
        /// Do not ask for confirmation; destroy provider-managed relays
        #[arg(long)]
        yes: bool,
    },

    /// Hidden: inspect the resolved config
    #[command(hide = true)]
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Args, Clone, Default)]
struct RelayArgs {
    /// Relay URL (overrides config and RAILGATE_RELAY_URL)
    #[arg(short = 'r', long, value_name = "URL")]
    relay: Option<String>,
    /// Relay token (overrides config and RAILGATE_TOKEN)
    #[arg(short = 't', long, value_name = "TOKEN")]
    token: Option<String>,
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Log in to a provider plugin
    Login {
        #[arg(value_name = "PLUGIN")]
        plugin: String,
    },
    /// Remove a provider plugin's stored credentials
    Logout {
        #[arg(value_name = "PLUGIN")]
        plugin: String,
    },
    /// Show the authenticated account, if any
    Whoami {
        #[arg(value_name = "PLUGIN")]
        plugin: String,
    },
}

#[derive(Debug, Subcommand)]
enum DomainCommand {
    /// Register a wildcard domain and print (or apply) its DNS records
    Add {
        /// Wildcard domain, e.g. *.tunnels.example.com
        #[arg(value_name = "DOMAIN")]
        domain: Option<String>,
        /// DNS plugin to apply the records with (e.g. cloudflare)
        #[arg(long, value_name = "PLUGIN")]
        dns: Option<String>,
        #[command(flatten)]
        relay: RelayArgs,
    },
    /// Check domain/certificate progress
    Status {
        #[command(flatten)]
        relay: RelayArgs,
    },
    /// Remove the custom domain from the relay
    Remove {
        #[command(flatten)]
        relay: RelayArgs,
    },
}

#[derive(Debug, Subcommand)]
enum PluginCommand {
    /// List discovered plugins with version and capabilities
    List,
    /// Print the plugin search path
    Path,
    /// Install a plugin from a release name, local executable, or http(s) URL
    #[command(disable_version_flag = true)]
    Install {
        /// Path to a `railgate-<name>` executable, or an http(s) URL
        #[arg(value_name = "PATH_OR_URL")]
        source: String,
        /// Verify a downloaded file against this SHA-256 (64 hex chars)
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
        /// Release version to install (first-party names only)
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the migrated v2 config as JSON
    Show,
    /// Print the config file path
    Path,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let style = Style::auto();
    if !matches!(&cli.command, Command::Upgrade { .. }) {
        upgrade::spawn_update_notice(style);
    }
    match dispatch(cli, style).await {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            ui::print_fatal(style, &format!("{err:#}"), &[]);
            std::process::exit(1);
        }
    }
}

async fn dispatch(cli: Cli, style: Style) -> Result<i32> {
    let relay_name = cli.relay_name.clone();
    match cli.command {
        Command::Serve => {
            serve::run().await?;
            Ok(0)
        }
        Command::Http {
            local,
            subdomain,
            force,
            host_header,
            inspect,
            basic_auth,
            allow_ip,
            relay,
            reconnect_attempts,
            reconnect_delay_ms,
        } => {
            let resolved = resolve(&relay, relay_name.clone())?;
            let target = parse_local_target(&local)?;
            let mut tunnel = LocalTunnel::http("http", &target);
            if let Some(subdomain) = subdomain.filter(|value| !value.trim().is_empty()) {
                tunnel = tunnel.with_name(subdomain);
            }
            tunnel = tunnel.with_force(force);
            if let Some(host_header) = host_header.filter(|value| !value.trim().is_empty()) {
                tunnel.spec.kind = TunnelKind::Http {
                    host_header: Some(host_header),
                    basic_auth: None,
                    allow_ips: Vec::new(),
                };
            }
            if let Some(credentials) = basic_auth.filter(|value| !value.trim().is_empty()) {
                tunnel = tunnel.with_basic_auth(credentials);
            }
            for cidr in allow_ip {
                tunnel = tunnel.with_allow_ip(cidr);
            }
            let inspector = match inspect {
                Some(addr) => {
                    let handle =
                        railgate_client::start_inspector(connect::parse_listen(&addr)?).await?;
                    tunnel = tunnel.with_inspector(handle.inspector());
                    Some(handle)
                }
                None => None,
            };
            let config = SessionConfig {
                relay_url: resolved.url.clone(),
                token: resolved.token.clone(),
                tunnels: vec![tunnel],
                connects: Vec::new(),
                prefix_logs: false,
                combined: false,
                panel_title: "railgate tunnel active",
                reconnect: tunnel::reconnect_policy(reconnect_attempts, reconnect_delay_ms),
                summary: SummaryMode::Requests,
                inspector: inspector.as_ref().map(|handle| handle.addr()),
            };
            let code = tunnel::run_session(config).await;
            if let Some(handle) = inspector {
                handle.shutdown().await;
            }
            code
        }
        Command::Tcp {
            local,
            remote_port,
            allow_ip,
            relay,
            reconnect_attempts,
            reconnect_delay_ms,
        } => {
            let resolved = resolve(&relay, relay_name.clone())?;
            let target = parse_local_target(&local)?;
            if remote_port == Some(0) {
                bail!("--remote-port must be greater than zero");
            }
            let mut tunnel = LocalTunnel::tcp("tcp", &target);
            if let Some(port) = remote_port {
                tunnel.spec.kind = TunnelKind::Tcp {
                    remote_port: Some(port),
                    allow_ips: Vec::new(),
                };
            }
            for cidr in allow_ip {
                tunnel = tunnel.with_allow_ip(cidr);
            }
            let config = SessionConfig {
                relay_url: resolved.url.clone(),
                token: resolved.token.clone(),
                tunnels: vec![tunnel],
                connects: Vec::new(),
                prefix_logs: false,
                combined: false,
                panel_title: "railgate tunnel active",
                reconnect: tunnel::reconnect_policy(reconnect_attempts, reconnect_delay_ms),
                summary: SummaryMode::Connections,
                inspector: None,
            };
            tunnel::run_session(config).await
        }
        Command::Proxy {
            socks5,
            http,
            proxy_auth,
            allow_lan,
            relay,
            reconnect_attempts,
            reconnect_delay_ms,
        } => {
            let resolved = resolve(&relay, relay_name.clone())?;
            let options = proxy::ProxyOptions {
                socks5,
                http,
                auth: proxy_auth,
                allow_lan,
            };
            proxy::run(
                style,
                options,
                resolved.url,
                resolved.token,
                tunnel::reconnect_policy(reconnect_attempts, reconnect_delay_ms),
            )
            .await
        }
        Command::Connect {
            target,
            listen,
            relay,
            reconnect_attempts,
            reconnect_delay_ms,
        } => {
            let resolved = resolve(&relay, relay_name.clone())?;
            let listen = connect::parse_listen(&listen)?;
            let target = connect::resolve_target(&resolved, &target, style).await?;
            let config = SessionConfig {
                relay_url: resolved.url.clone(),
                token: resolved.token.clone(),
                tunnels: Vec::new(),
                connects: vec![ConnectSpec {
                    name: "connect".to_owned(),
                    address: target.address,
                    display: target.display,
                    listen,
                }],
                prefix_logs: false,
                combined: false,
                panel_title: "railgate connect active",
                reconnect: tunnel::reconnect_policy(reconnect_attempts, reconnect_delay_ms),
                summary: SummaryMode::Connections,
                inspector: None,
            };
            tunnel::run_session(config).await
        }
        Command::Up {
            config: path,
            relay,
            reconnect_attempts,
            reconnect_delay_ms,
        } => {
            let project = project::load(&path)?;
            let parsed = project::validate(&project)?;
            let selected_relay = relay_name.clone().or_else(|| project.relay.clone());
            let resolved = resolve(&relay, selected_relay)?;
            let proxy_options = project.proxy.as_ref().map(|proxy| proxy::ProxyOptions {
                socks5: proxy.socks5.clone(),
                http: proxy.http.clone(),
                auth: proxy.auth.clone(),
                allow_lan: proxy.allow_lan,
            });

            if parsed.is_empty() {
                if let Some(options) = proxy_options {
                    return proxy::run(
                        style,
                        options,
                        resolved.url,
                        resolved.token,
                        tunnel::reconnect_policy(reconnect_attempts, reconnect_delay_ms),
                    )
                    .await;
                }
                bail!("project file has no runnable tunnels");
            }

            let proxy_runtime = match proxy_options {
                Some(options) => {
                    let config = options.resolve(style)?;
                    Some(
                        proxy::spawn(
                            config,
                            resolved.url.clone(),
                            resolved.token.clone(),
                            tunnel::reconnect_policy(reconnect_attempts, reconnect_delay_ms),
                            style,
                        )
                        .await?,
                    )
                }
                None => None,
            };

            let mut tunnels = Vec::new();
            let mut connects = Vec::new();
            let mut inspector_handle: Option<railgate_client::InspectorHandle> = None;
            for entry in parsed {
                match entry {
                    project::ParsedTunnel::Http {
                        name,
                        target,
                        subdomain,
                        host_header,
                        basic_auth,
                        allow_ips,
                        inspect,
                    } => {
                        let mut tunnel = LocalTunnel::http(name.clone(), target);
                        if let Some(subdomain) = subdomain {
                            tunnel = tunnel.with_name(subdomain);
                        }
                        if let Some(host_header) = host_header {
                            tunnel.spec.kind = TunnelKind::Http {
                                host_header: Some(host_header),
                                basic_auth: None,
                                allow_ips: Vec::new(),
                            };
                        }
                        if let Some(credentials) = basic_auth {
                            tunnel = tunnel.with_basic_auth(credentials);
                        }
                        for cidr in allow_ips {
                            tunnel = tunnel.with_allow_ip(cidr);
                        }
                        if inspect {
                            if inspector_handle.is_none() {
                                inspector_handle = Some(
                                    railgate_client::start_inspector(connect::parse_listen(
                                        "4040",
                                    )?)
                                    .await?,
                                );
                            }
                            tunnel = tunnel.with_inspector(
                                inspector_handle.as_ref().expect("just set").inspector(),
                            );
                        }
                        tunnels.push(tunnel);
                    }
                    project::ParsedTunnel::Tcp {
                        name,
                        target,
                        remote_port,
                        allow_ips,
                    } => {
                        let mut tunnel = LocalTunnel::tcp(name.clone(), target);
                        if let Some(port) = remote_port {
                            tunnel.spec.kind = TunnelKind::Tcp {
                                remote_port: Some(port),
                                allow_ips: Vec::new(),
                            };
                        }
                        for cidr in allow_ips {
                            tunnel = tunnel.with_allow_ip(cidr);
                        }
                        tunnels.push(tunnel);
                    }
                    project::ParsedTunnel::Connect {
                        name,
                        target,
                        listen,
                    } => {
                        let resolved_target =
                            connect::resolve_target(&resolved, &target, style).await?;
                        connects.push(ConnectSpec {
                            name,
                            address: resolved_target.address,
                            display: resolved_target.display,
                            listen,
                        });
                    }
                }
            }

            let config = SessionConfig {
                relay_url: resolved.url.clone(),
                token: resolved.token.clone(),
                tunnels,
                connects,
                prefix_logs: true,
                combined: true,
                panel_title: "railgate tunnels active",
                reconnect: tunnel::reconnect_policy(reconnect_attempts, reconnect_delay_ms),
                summary: SummaryMode::Requests,
                inspector: inspector_handle.as_ref().map(|handle| handle.addr()),
            };
            let code = tunnel::run_session(config).await;
            if let Some(handle) = inspector_handle {
                handle.shutdown().await;
            }
            if let Some(proxy) = proxy_runtime {
                proxy.shutdown().await;
            }
            code
        }
        Command::Setup {
            manual,
            provider,
            name,
            project_name,
            workspace,
            image,
            yes,
        } => {
            setup::run(
                setup::SetupOptions {
                    manual,
                    provider,
                    name,
                    relay_name: relay_name.clone(),
                    project_name,
                    workspace,
                    image,
                    yes,
                },
                style,
            )
            .await?;
            Ok(0)
        }
        Command::Auth { command } => {
            let (action, plugin) = match command {
                AuthCommand::Login { plugin } => (AuthAction::Login, plugin),
                AuthCommand::Logout { plugin } => (AuthAction::Logout, plugin),
                AuthCommand::Whoami { plugin } => (AuthAction::Whoami, plugin),
            };
            auth::run(action, &plugin, style).await?;
            Ok(0)
        }
        Command::Status { relay } => {
            let flags = resolve_flags(&relay, relay_name.clone());
            let healthy = status::run(style, relay_name.clone(), &flags).await?;
            Ok(if healthy { 0 } else { 1 })
        }
        Command::Domain { command } => {
            match command {
                DomainCommand::Add { domain, dns, relay } => {
                    let flags = resolve_flags(&relay, relay_name.clone());
                    domain::add(style, &flags, domain, dns).await?;
                }
                DomainCommand::Status { relay } => {
                    let flags = resolve_flags(&relay, relay_name.clone());
                    domain::status(style, &flags).await?;
                }
                DomainCommand::Remove { relay } => {
                    let flags = resolve_flags(&relay, relay_name.clone());
                    domain::remove(style, &flags).await?;
                }
            }
            Ok(0)
        }
        Command::Plugin { command } => {
            match command {
                PluginCommand::List => plugin_cmd::list(style).await?,
                PluginCommand::Path => plugin_cmd::path(style)?,
                PluginCommand::Install {
                    source,
                    sha256,
                    version,
                } => plugin_cmd::install(style, source, sha256, version).await?,
            }
            Ok(0)
        }
        Command::Upgrade {
            check,
            pre,
            version,
            yes,
            cli,
            plugins,
            relays,
            exe_path,
        } => {
            upgrade::run(
                style,
                upgrade::UpgradeOptions {
                    check,
                    pre,
                    version,
                    yes,
                    cli,
                    plugins,
                    relays,
                    relay_name: relay_name.clone(),
                    exe_path,
                },
            )
            .await
        }
        Command::Reset { yes } => {
            reset::run(style, yes).await?;
            Ok(0)
        }
        Command::Config { command } => {
            match command {
                ConfigCommand::Show => {
                    let config = config::load()?;
                    println!("{}", serde_json::to_string_pretty(&config)?);
                }
                ConfigCommand::Path => println!("{}", config::config_path()?.display()),
            }
            Ok(0)
        }
    }
}

fn resolve(relay: &RelayArgs, relay_name: Option<String>) -> Result<config::ResolvedRelay> {
    config::resolve(&resolve_flags(relay, relay_name))
}

fn resolve_flags(relay: &RelayArgs, relay_name: Option<String>) -> config::ResolveFlags {
    config::ResolveFlags {
        relay: relay.relay.clone(),
        token: relay.token.clone(),
        relay_name,
    }
}

/// `3000` -> `localhost:3000`; `host:port` is validated but left alone.
fn parse_local_target(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        bail!("local target must not be empty");
    }
    if input.contains("://") {
        bail!("expected a port (3000) or host:port (localhost:3000), not a URL: {input:?}");
    }
    if input.chars().all(|ch| ch.is_ascii_digit()) {
        let port: u16 = input
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid port {input:?}"))?;
        if port == 0 {
            bail!("port must be greater than zero");
        }
        return Ok(format!("localhost:{port}"));
    }
    project::validate_host_port(input)?;
    Ok(input.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_target_accepts_ports_and_host_ports() {
        assert_eq!(parse_local_target("3000").unwrap(), "localhost:3000");
        assert_eq!(
            parse_local_target("localhost:3000").unwrap(),
            "localhost:3000"
        );
        assert_eq!(
            parse_local_target("127.0.0.1:8080").unwrap(),
            "127.0.0.1:8080"
        );
        assert!(parse_local_target("0").is_err());
        assert!(parse_local_target("http://localhost:3000").is_err());
        assert!(parse_local_target("localhost").is_err());
    }
}
