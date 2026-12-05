//! Tunnel session driver: `http`, `tcp`, `connect` and `up`.
//!
//! `railgate-client` owns the wire protocol and emits [`ClientEvent`]s; this
//! module renders them: connecting spinner, the boxed panel, request log lines,
//! notices, reconnect status and the Ctrl+C summary.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use railgate_client::{
    run as run_client, run_connect, ClientConfig, ClientEvent, ConnectConfig, LocalTunnel,
    ReconnectPolicy,
};
use railgate_proto::{RegisteredTunnel, RelayInfo};
use tokio::sync::{mpsc, watch};

use crate::ui::{
    format_elapsed, print_fatal, print_info, print_notice, print_panel, print_success,
    print_warning, timestamp, tunnel_urls, write_request_log, Spinner, Style,
};

/// What the Ctrl+C summary counts for this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryMode {
    /// HTTP request exchanges (also used by `up`).
    Requests,
    /// Accepted TCP/connect connections.
    Connections,
}

/// One reverse-connect listener in a session.
#[derive(Debug, Clone)]
pub struct ConnectSpec {
    pub name: String,
    /// `host:port` the relay dials.
    pub address: String,
    /// Original target shown to the user (provider URI or host:port).
    pub display: String,
    pub listen: SocketAddr,
}

/// Everything needed to run one or more client sessions with a shared log.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub relay_url: String,
    pub token: Option<String>,
    pub tunnels: Vec<LocalTunnel>,
    pub connects: Vec<ConnectSpec>,
    /// Prefix request/notice lines with the tunnel name (`railgate up`).
    pub prefix_logs: bool,
    /// One combined panel for all tunnels (`railgate up`).
    pub combined: bool,
    pub panel_title: &'static str,
    pub reconnect: ReconnectPolicy,
    pub summary: SummaryMode,
    /// Address of the local inspector, shown in the panel when enabled.
    pub inspector: Option<SocketAddr>,
}

impl SessionConfig {
    fn has_expose(&self) -> bool {
        !self.tunnels.is_empty()
    }
}

/// Reconnect policy from hidden flags/env used by tests and debugging.
pub fn reconnect_policy(attempts: Option<u32>, base_delay_ms: Option<u64>) -> ReconnectPolicy {
    let mut policy = ReconnectPolicy::default();
    if let Some(attempts) = attempts.or_else(|| {
        std::env::var("RAILGATE_RECONNECT_MAX_ATTEMPTS")
            .ok()
            .and_then(|value| value.parse().ok())
    }) {
        policy.max_attempts = attempts;
    }
    if let Some(ms) = base_delay_ms.or_else(|| {
        std::env::var("RAILGATE_RECONNECT_BASE_MS")
            .ok()
            .and_then(|value| value.parse().ok())
    }) {
        policy.base_delay = Duration::from_millis(ms.max(1));
    }
    policy
}

/// Run the session(s) until Ctrl+C or a fatal error.
///
/// Returns the process exit code (0 graceful, 1 fatal).
pub async fn run_session(config: SessionConfig) -> Result<i32> {
    if !config.has_expose() && config.connects.is_empty() {
        bail!("nothing to run: no tunnels or connect targets");
    }

    let (events_tx, mut events_rx) = mpsc::channel::<(Option<String>, ClientEvent)>(512);
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut handles = Vec::new();

    if config.has_expose() {
        let (tx, mut rx) = mpsc::channel(256);
        let forward = events_tx.clone();
        let client_config = ClientConfig {
            relay_url: config.relay_url.clone(),
            token: config.token.clone(),
            tunnels: config.tunnels.clone(),
            reconnect: config.reconnect.clone(),
            ca_file: std::env::var_os("RAILGATE_CA_FILE").map(std::path::PathBuf::from),
        };
        let shutdown = shutdown_signal(stop_rx.clone());
        let error_tx = tx.clone();
        handles.push(tokio::spawn(async move {
            if let Err(err) = run_client(client_config, tx, shutdown).await {
                let _ = error_tx
                    .send(ClientEvent::Fatal {
                        message: format!("{err:#}"),
                    })
                    .await;
            }
        }));
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if forward.send((None, event)).await.is_err() {
                    break;
                }
            }
        });
    }

    for spec in &config.connects {
        let (tx, mut rx) = mpsc::channel(256);
        let forward = events_tx.clone();
        let name = spec.name.clone();
        let connect_config = ConnectConfig {
            relay_url: config.relay_url.clone(),
            token: config.token.clone(),
            target: spec.address.clone(),
            listen: spec.listen,
            reconnect: config.reconnect.clone(),
            ca_file: std::env::var_os("RAILGATE_CA_FILE").map(std::path::PathBuf::from),
        };
        let shutdown = shutdown_signal(stop_rx.clone());
        let error_tx = tx.clone();
        handles.push(tokio::spawn(async move {
            if let Err(err) = run_connect(connect_config, tx, shutdown).await {
                let _ = error_tx
                    .send(ClientEvent::Fatal {
                        message: format!("{err:#}"),
                    })
                    .await;
            }
        }));
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if forward.send((Some(name.clone()), event)).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(events_tx);

    let mut renderer = Renderer::new(&config);
    let mut interrupted = false;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            event = events_rx.recv() => match event {
                Some((tag, event)) => renderer.handle(tag, event),
                None => break,
            },
            _ = &mut ctrl_c => {
                interrupted = true;
                renderer.stop_spinner();
                break;
            }
        }
    }

    // Tell every session to close its WebSocket and stop listening.
    let _ = stop_tx.send(true);
    for handle in handles {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    if interrupted {
        renderer.print_summary();
        Ok(0)
    } else if renderer.fatal {
        Ok(1)
    } else {
        Ok(0)
    }
}

async fn shutdown_signal(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    start: Option<Instant>,
    requests: u64,
    connections: u64,
}

#[derive(Debug)]
struct PanelState {
    relay: Option<RelayInfo>,
    tunnels: Vec<RegisteredTunnel>,
    listening: BTreeMap<String, SocketAddr>,
    /// Local forwarding targets by tunnel id, for the panel.
    targets: BTreeMap<String, String>,
    registered: bool,
    printed: bool,
}

struct Renderer {
    style: Style,
    spinner: Spinner,
    relay_display: String,
    prefix_logs: bool,
    combined: bool,
    panel_title: &'static str,
    has_expose: bool,
    expected_connects: Vec<ConnectSpec>,
    panel: PanelState,
    stats: Stats,
    summary: SummaryMode,
    inspector: Option<SocketAddr>,
    fatal: bool,
    connected_once: bool,
    registered_once: bool,
    /// Buffered stdout for request log lines (one syscall per batch, not per
    /// request). Flushed before any other output to preserve ordering.
    log_out: std::io::BufWriter<std::io::Stdout>,
}

impl Renderer {
    fn new(config: &SessionConfig) -> Self {
        Self {
            style: Style::auto(),
            spinner: Spinner::new(),
            relay_display: config.relay_url.clone(),
            prefix_logs: config.prefix_logs,
            combined: config.combined,
            panel_title: config.panel_title,
            has_expose: config.has_expose(),
            expected_connects: config.connects.clone(),
            panel: PanelState {
                relay: None,
                tunnels: Vec::new(),
                listening: BTreeMap::new(),
                targets: config
                    .tunnels
                    .iter()
                    .map(|tunnel| (tunnel.spec.id.clone(), tunnel.target.clone()))
                    .collect(),
                registered: false,
                printed: false,
            },
            stats: Stats::default(),
            summary: config.summary,
            inspector: config.inspector,
            fatal: false,
            connected_once: false,
            registered_once: false,
            log_out: std::io::BufWriter::new(std::io::stdout()),
        }
    }

    fn stop_spinner(&mut self) {
        self.spinner.stop();
    }

    fn handle(&mut self, tag: Option<String>, event: ClientEvent) {
        if !matches!(event, ClientEvent::Request(_)) {
            // Keep request-log lines (buffered) in order with other output.
            let _ = std::io::Write::flush(&mut self.log_out);
        }
        match event {
            ClientEvent::Connecting { attempt } => self.on_connecting(attempt),
            ClientEvent::Registered { relay, tunnels } => self.on_registered(relay, tunnels),
            ClientEvent::Request(log) => {
                self.stats.requests += 1;
                if self.stats.start.is_none() {
                    self.stats.start = Some(Instant::now());
                }
                let prefix = self
                    .prefix_logs
                    .then_some(log.tunnel.as_str())
                    .filter(|name| !name.is_empty());
                let _ = write_request_log(&mut self.log_out, self.style, &log, prefix);
            }
            ClientEvent::TcpConnection { tunnel, peer } => {
                self.stats.connections += 1;
                self.stats.start.get_or_insert_with(Instant::now);
                self.print_connection_line(
                    tag.as_deref(),
                    Some(&tunnel),
                    "TCP",
                    &format!("open  from {}", peer.as_deref().unwrap_or("unknown")),
                );
            }
            ClientEvent::ConnectOpen { target } => {
                self.stats.connections += 1;
                self.stats.start.get_or_insert_with(Instant::now);
                self.print_connection_line(
                    tag.as_deref(),
                    None,
                    "CONN",
                    &format!("open → {target}"),
                );
            }
            ClientEvent::Notice { message, .. } => {
                self.spinner.stop();
                print_notice(self.style, &message);
            }
            ClientEvent::RelayError {
                message, tunnel_id, ..
            } => {
                self.spinner.stop();
                let prefix = self
                    .tunnel_label(tag.as_deref(), tunnel_id.as_deref())
                    .map(|name| format!("[{}] ", self.style.cyan(&name)))
                    .unwrap_or_default();
                print_warning(self.style, &format!("{prefix}{message}"));
            }
            ClientEvent::LocalUnreachable { tunnel, target, .. } => {
                self.spinner.stop();
                let message = format!("{target} is not responding — is your server running?");
                let message = match self.tunnel_label(tag.as_deref(), Some(&tunnel)) {
                    Some(name) => format!("[{}] {message}", self.style.cyan(&name)),
                    None => message,
                };
                print_notice(self.style, &message);
            }
            ClientEvent::LocalRecovered { tunnel, target, .. } => {
                self.spinner.stop();
                let target = match self.tunnel_label(tag.as_deref(), Some(&tunnel)) {
                    Some(name) => format!("[{}] {target}", self.style.cyan(&name)),
                    None => target,
                };
                print_success(self.style, &format!("{target} is responding again"));
            }
            ClientEvent::Disconnected { reason } => self.on_disconnected(&reason),
            ClientEvent::Listening { addr } => {
                if let Some(name) = tag {
                    self.panel.listening.insert(name, addr);
                    self.maybe_print_panel();
                }
            }
            ClientEvent::ConnectFailed { target, error } => {
                self.spinner.stop();
                print_warning(
                    self.style,
                    &format!("could not forward to {target}: {error}"),
                );
            }
            ClientEvent::Fatal { message } => self.on_fatal(&message),
        }
    }

    fn tunnel_label(&self, tag: Option<&str>, tunnel: Option<&str>) -> Option<String> {
        if !self.prefix_logs {
            return None;
        }
        tunnel
            .filter(|name| !name.is_empty())
            .or(tag)
            .map(str::to_owned)
    }

    fn on_connecting(&mut self, attempt: u32) {
        if attempt <= 1 {
            if self.spinner.is_tty() {
                self.spinner
                    .start(&format!("Connecting to relay at {}...", self.relay_display));
            } else {
                println!(
                    "  {}",
                    self.style
                        .dim(&format!("Connecting to relay at {}...", self.relay_display))
                );
            }
        } else {
            let message = format!("Reconnecting to relay (attempt {attempt})...");
            // Always print the attempt: spinners are invisible in captured
            // logs (CI, script transcripts, `| tee`), and reconnect progress
            // is the one thing users need to see there.
            self.spinner.stop();
            println!("  {}", self.style.cyan(&format!("↻ {message}")));
            if self.spinner.is_tty() {
                self.spinner.start(&message);
            }
        }
    }

    fn on_registered(&mut self, relay: RelayInfo, tunnels: Vec<RegisteredTunnel>) {
        self.spinner.stop();
        self.stats.start.get_or_insert_with(Instant::now);
        let reconnected = self.registered_once;
        self.panel.relay = Some(relay);
        self.panel.tunnels = tunnels;
        self.panel.registered = true;
        let _ = self.maybe_print_panel();
        self.connected_once = true;
        self.registered_once = true;
        if reconnected {
            print_success(self.style, "Reconnected to relay");
        }
    }

    fn on_disconnected(&mut self, reason: &str) {
        self.spinner.stop();
        if self.connected_once {
            print_warning(self.style, &format!("connection lost: {reason}"));
        } else {
            print_info(self.style, reason);
        }
        if self.spinner.is_tty() {
            self.spinner.start("Reconnecting to relay...");
        }
    }

    fn on_fatal(&mut self, message: &str) {
        self.spinner.stop();
        self.fatal = true;
        print_fatal(self.style, message, &fatal_hints(message));
    }

    fn is_panel_ready(&self) -> bool {
        // Wait for the relay registration so the panel never appears before
        // "Connecting to relay…" (especially for connect-only sessions).
        let expose_ready = !self.has_expose || self.panel.relay.is_some();
        let connects_ready = self.expected_connects.len() == self.panel.listening.len();
        self.panel.registered && expose_ready && connects_ready
    }

    /// Returns true when the panel was printed.
    fn maybe_print_panel(&mut self) -> bool {
        if self.panel.printed || !self.is_panel_ready() {
            return false;
        }
        let (lines, notes) = self.panel_lines();
        print_panel(self.style, self.panel_title, &lines, &notes);
        self.panel.printed = true;
        true
    }

    fn panel_lines(&self) -> (Vec<String>, Vec<String>) {
        let style = self.style;
        let mut lines = Vec::new();
        let mut notes = Vec::new();
        let mut used_path = false;

        if let Some(relay) = &self.panel.relay {
            for tunnel in &self.panel.tunnels {
                let (primary, secondary, tunnel_used_path) = tunnel_urls(relay, tunnel);
                used_path |= tunnel_used_path;
                if self.combined {
                    lines.push(format!("[{}] → {}", style.cyan(&tunnel.id), primary));
                } else {
                    lines.push(format!("→ {primary}"));
                }

                if let Some(secondary) = secondary {
                    let suffix = if !relay.wildcard_tls {
                        style.dim(" (needs custom wildcard domain)")
                    } else {
                        String::new()
                    };
                    let indent = if self.combined { "      " } else { "  " };
                    lines.push(format!("{indent}{secondary}{suffix}"));
                }

                let target = self
                    .panel_tunnel_target(&tunnel.id)
                    .unwrap_or_else(|| "local target".to_owned());
                let forwarding = match tunnel.kind.as_str() {
                    "tcp" => format!("tcp://{target}"),
                    _ => format!("http://{target}"),
                };
                if self.combined {
                    lines.push(format!("      forwarding to {forwarding}"));
                } else {
                    lines.push(format!("  forwarding to {forwarding}"));
                }
            }
        }

        for connect in &self.expected_connects {
            if let Some(addr) = self.panel.listening.get(&connect.name) {
                let via = format!("{} via {}", connect.display, self.relay_display);
                if self.combined {
                    lines.push(format!(
                        "[{}] Listening on {addr} → {via}",
                        style.cyan(&connect.name)
                    ));
                } else {
                    lines.push(format!("Listening on {addr} → {via}"));
                }
            }
        }

        if let Some(addr) = self.inspector {
            lines.push(format!("Inspector: http://{addr}"));
        }

        lines.push(String::new());
        lines.push("Press Ctrl+C to disconnect".to_owned());

        if used_path {
            notes.push(
                "path mode: redirects, cookies & most assets are rewritten automatically."
                    .to_owned(),
            );
            notes.push("for a clean per-tunnel subdomain, run railgate domain add".to_owned());
        }
        (lines, notes)
    }

    fn panel_tunnel_target(&self, id: &str) -> Option<String> {
        self.panel.targets.get(id).cloned()
    }

    fn print_connection_line(
        &self,
        tag: Option<&str>,
        tunnel: Option<&str>,
        kind: &str,
        detail: &str,
    ) {
        let prefix = self
            .tunnel_label(tag, tunnel)
            .map(|name| format!("[{}] ", self.style.cyan(&name)))
            .unwrap_or_default();
        let line = format!("{}  {kind}  {detail}", timestamp());
        println!("  {}{}", prefix, self.style.dim(&line));
    }

    fn print_summary(&mut self) {
        let _ = std::io::Write::flush(&mut self.log_out);
        let (count, noun) = match self.summary {
            SummaryMode::Requests => (self.stats.requests, "request"),
            SummaryMode::Connections => (self.stats.connections, "connection"),
        };
        let plural = if count == 1 { noun } else { plural(noun) };
        println!();
        println!();
        println!(
            "  Tunnel closed. {} {} served over {}.",
            count,
            plural,
            format_elapsed(
                self.stats
                    .start
                    .map(|start| start.elapsed())
                    .unwrap_or_default()
            )
        );
        println!();
    }
}

fn plural(noun: &str) -> &'static str {
    match noun {
        "connection" => "connections",
        _ => "requests",
    }
}

fn fatal_hints(message: &str) -> Vec<String> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("already in use") {
        vec![
            "Try a different name with --subdomain <name>, or omit it for a random one.".to_owned(),
            "Use --force to take the name from a live tunnel.".to_owned(),
        ]
    } else if lower.contains("authentication") || lower.contains("401") || lower.contains("token") {
        vec![
            "Check RAILGATE_TOKEN or the token saved by `railgate setup`.".to_owned(),
            "If the relay token changed, run `railgate setup` again.".to_owned(),
        ]
    } else if lower.contains("protocol") {
        vec!["Upgrade the relay or the CLI so both speak protocol 3.".to_owned()]
    } else if lower.contains("unreachable after") {
        vec![
            "Check that the relay is running and reachable.".to_owned(),
            "Start one with `railgate serve`, or deploy one with `railgate setup`.".to_owned(),
        ]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> SessionConfig {
        SessionConfig {
            relay_url: "wss://relay.example.com".to_owned(),
            token: None,
            tunnels: vec![
                LocalTunnel::http("web", "localhost:3000"),
                LocalTunnel::tcp("db", "localhost:5432"),
            ],
            connects: vec![ConnectSpec {
                name: "api".to_owned(),
                address: "api.internal:8080".to_owned(),
                display: "railway://api:8080".to_owned(),
                listen: "127.0.0.1:8080".parse().unwrap(),
            }],
            prefix_logs: true,
            combined: true,
            panel_title: "railgate tunnels active",
            reconnect: ReconnectPolicy::default(),
            summary: SummaryMode::Requests,
            inspector: Some("127.0.0.1:4040".parse().unwrap()),
        }
    }

    #[test]
    fn combined_panel_lists_expose_and_connect_entries() {
        let mut renderer = Renderer::new(&config());
        renderer.panel.relay = Some(RelayInfo {
            version: "0.7.0".into(),
            base_domain: "relay.example.com".into(),
            protocol: "https".into(),
            wildcard_tls: false,
        });
        renderer.panel.tunnels = vec![
            RegisteredTunnel {
                id: "web".into(),
                name: "web".into(),
                kind: "http".into(),
                url: Some("https://web.relay.example.com".into()),
                path_url: Some("https://relay.example.com/_t/web".into()),
                tcp_addr: None,
            },
            RegisteredTunnel {
                id: "db".into(),
                name: "db".into(),
                kind: "tcp".into(),
                url: None,
                path_url: None,
                tcp_addr: Some("relay.example.com:20001".into()),
            },
        ];
        renderer
            .panel
            .listening
            .insert("api".to_owned(), "127.0.0.1:8080".parse().unwrap());

        let (lines, notes) = renderer.panel_lines();
        let text = lines.join("\n");
        // Path URL is primary because wildcard_tls is false.
        assert!(
            text.contains("[web] → https://relay.example.com/_t/web"),
            "{text}"
        );
        assert!(text.contains("https://web.relay.example.com"), "{text}");
        assert!(
            text.contains("[db] → tcp://relay.example.com:20001"),
            "{text}"
        );
        assert!(
            text.contains(
                "Listening on 127.0.0.1:8080 → railway://api:8080 via wss://relay.example.com"
            ),
            "{text}"
        );
        assert!(text.contains("Press Ctrl+C to disconnect"), "{text}");
        assert!(text.contains("Inspector: http://127.0.0.1:4040"), "{text}");
        assert!(notes.iter().any(|note| note.contains("path mode")));
    }

    #[test]
    fn fatal_hints_cover_name_conflicts_and_auth() {
        assert!(fatal_hints("subdomain already in use")
            .iter()
            .any(|hint| hint.contains("--subdomain")));
        assert!(fatal_hints("authentication failed: HTTP 401")
            .iter()
            .any(|hint| hint.contains("RAILGATE_TOKEN")));
        assert!(fatal_hints("something odd").is_empty());
    }
}
