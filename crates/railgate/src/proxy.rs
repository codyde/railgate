//! `railgate proxy`: a local SOCKS5/HTTP forward proxy that egresses through
//! the relay's existing `Connect` streams.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use railgate_client::{
    ClientEvent, ConnectError, ConnectSession, ConnectSessionConfig, ReconnectPolicy,
};
use tokio::io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::connect;
use crate::ui::{
    format_elapsed, print_fatal, print_info, print_notice, print_panel, print_success,
    print_warning, timestamp, Spinner, Style,
};

const DEFAULT_SOCKS: &str = "127.0.0.1:1080";
const MAX_HTTP_HEAD: usize = 64 * 1024;
const SOCKS_VERSION: u8 = 5;

/// CLI/YAML options before sockets are bound.
#[derive(Debug, Clone, Default)]
pub struct ProxyOptions {
    pub socks5: Option<String>,
    pub http: Option<String>,
    pub auth: Option<String>,
    pub allow_lan: bool,
}

#[derive(Debug, Clone)]
pub struct ProxyAuth {
    pub user: String,
    pub password: String,
}

impl ProxyAuth {
    fn parse(raw: &str) -> Result<Self> {
        let (user, password) = raw
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("--proxy-auth must be `user:password`"))?;
        if user.is_empty() {
            bail!("--proxy-auth user must not be empty");
        }
        Ok(Self {
            user: user.to_owned(),
            password: password.to_owned(),
        })
    }

    fn matches(&self, user: &str, password: &str) -> bool {
        // Compare both fields even when the user differs, to keep timing flat.
        let user_ok = self.user == user;
        let pass_ok = self.password == password;
        user_ok & pass_ok
    }
}

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub socks5: Option<SocketAddr>,
    pub http: Option<SocketAddr>,
    pub auth: Option<ProxyAuth>,
}

impl ProxyOptions {
    /// Resolve defaults, validate addresses, enforce loopback unless
    /// `--allow-lan`, and parse auth.
    pub fn resolve(&self, style: Style) -> Result<ProxyConfig> {
        let mut socks = self.socks5.as_deref();
        let http = self.http.as_deref();
        if socks.is_none() && http.is_none() {
            socks = Some(DEFAULT_SOCKS);
        }
        let socks = match socks {
            Some(raw) => Some(connect::parse_listen(raw).context("invalid --socks5 address")?),
            None => None,
        };
        let http = match http {
            Some(raw) => Some(connect::parse_listen(raw).context("invalid --http address")?),
            None => None,
        };
        let mut non_loopback = Vec::new();
        for (label, address) in [("SOCKS5", socks), ("HTTP", http)] {
            if let Some(address) = address {
                if !address.ip().is_loopback() {
                    non_loopback.push(format!("{label} {address}"));
                }
            }
        }
        if !non_loopback.is_empty() {
            if !self.allow_lan {
                bail!(
                    "refusing to bind a non-loopback proxy address without --allow-lan: {}",
                    non_loopback.join(", ")
                );
            }
            print_warning(
                style,
                &format!(
                    "proxy listening on {}; anyone who can reach it can egress through your relay",
                    non_loopback.join(", ")
                ),
            );
        }
        let auth = self.auth.as_deref().map(ProxyAuth::parse).transpose()?;
        Ok(ProxyConfig {
            socks5: socks,
            http,
            auth,
        })
    }
}

/// A running proxy (listeners + relay session + UI event printer).
pub struct ProxyRuntime {
    session: Arc<ConnectSession>,
    listeners: Vec<JoinHandle<()>>,
    events: JoinHandle<()>,
    connections: Arc<AtomicU64>,
    fatal: Arc<AtomicBool>,
    status: watch::Receiver<bool>,
}

impl ProxyRuntime {
    pub fn connections(&self) -> u64 {
        self.connections.load(Ordering::Relaxed)
    }

    pub fn fatal(&self) -> bool {
        self.fatal.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> watch::Receiver<bool> {
        self.status.clone()
    }

    pub async fn shutdown(self) {
        for listener in self.listeners {
            listener.abort();
        }
        self.session.shutdown().await;
        let _ = self.events.await;
    }
}

/// Bind listeners and start the shared relay connect session.
pub async fn spawn(
    config: ProxyConfig,
    relay_url: String,
    token: Option<String>,
    reconnect: ReconnectPolicy,
    style: Style,
) -> Result<ProxyRuntime> {
    if config.socks5.is_none() && config.http.is_none() {
        bail!("at least one of --socks5 or --http is required");
    }
    let relay_display = relay_url.clone();
    let socks_listener = match config.socks5 {
        Some(address) => Some(
            TcpListener::bind(address)
                .await
                .with_context(|| format!("could not bind SOCKS5 proxy on {address}"))?,
        ),
        None => None,
    };
    let http_listener = match config.http {
        Some(address) => Some(
            TcpListener::bind(address)
                .await
                .with_context(|| format!("could not bind HTTP proxy on {address}"))?,
        ),
        None => None,
    };
    let socks_addr = match &socks_listener {
        Some(listener) => Some(listener.local_addr()?),
        None => None,
    };
    let http_addr = match &http_listener {
        Some(listener) => Some(listener.local_addr()?),
        None => None,
    };

    let (event_tx, event_rx) = mpsc::channel(256);
    let session = Arc::new(ConnectSession::start(
        ConnectSessionConfig {
            relay_url,
            token,
            reconnect,
            ca_file: std::env::var_os("RAILGATE_CA_FILE").map(std::path::PathBuf::from),
        },
        event_tx,
    )?);
    let connections = Arc::new(AtomicU64::new(0));
    let fatal = Arc::new(AtomicBool::new(false));
    let (status_tx, status_rx) = watch::channel(false);

    let mut listeners = Vec::new();
    if let Some(listener) = socks_listener {
        listeners.push(tokio::spawn(accept_socks(
            listener,
            session.clone(),
            style,
            config.auth.clone(),
            connections.clone(),
        )));
    }
    if let Some(listener) = http_listener {
        listeners.push(tokio::spawn(accept_http(
            listener,
            session.clone(),
            style,
            connections.clone(),
        )));
    }
    let events = tokio::spawn(render_events(
        event_rx,
        style,
        socks_addr,
        http_addr,
        config.auth.is_some(),
        relay_display,
        fatal.clone(),
        status_tx,
    ));

    Ok(ProxyRuntime {
        session,
        listeners,
        events,
        connections,
        fatal,
        status: status_rx,
    })
}

#[allow(clippy::too_many_arguments)]
async fn render_events(
    mut events: mpsc::Receiver<ClientEvent>,
    style: Style,
    socks: Option<SocketAddr>,
    http: Option<SocketAddr>,
    auth: bool,
    relay_display: String,
    fatal: Arc<AtomicBool>,
    status: watch::Sender<bool>,
) {
    let mut spinner = Spinner::new();
    let mut printed_panel = false;
    let mut connected_once = false;

    while let Some(event) = events.recv().await {
        match event {
            ClientEvent::Connecting { attempt } => {
                if attempt <= 1 {
                    if spinner.is_tty() {
                        spinner.start(&format!("Connecting to relay at {relay_display}..."));
                    } else {
                        println!(
                            "  {}",
                            style.dim(&format!("Connecting to relay at {relay_display}..."))
                        );
                    }
                } else {
                    let message = format!("Reconnecting to relay (attempt {attempt})...");
                    spinner.stop();
                    println!("  {}", style.cyan(&format!("↻ {message}")));
                    if spinner.is_tty() {
                        spinner.start(&message);
                    }
                }
            }
            ClientEvent::Registered { .. } => {
                spinner.stop();
                if !printed_panel {
                    print_proxy_panel(style, socks, http, auth, &relay_display);
                    printed_panel = true;
                } else if connected_once {
                    print_success(style, "Reconnected to relay");
                }
                connected_once = true;
            }
            ClientEvent::Disconnected { reason } => {
                spinner.stop();
                if connected_once {
                    print_warning(style, &format!("connection lost: {reason}"));
                } else {
                    print_info(style, &reason);
                }
                if spinner.is_tty() {
                    spinner.start("Reconnecting to relay...");
                }
            }
            ClientEvent::Notice { message, .. } => {
                spinner.stop();
                print_notice(style, &message);
            }
            ClientEvent::Fatal { message } => {
                spinner.stop();
                fatal.store(true, Ordering::SeqCst);
                print_fatal(style, &message, &[]);
                let _ = status.send(true);
                return;
            }
            _ => {}
        }
    }
    let _ = status.send(true);
}

fn print_proxy_panel(
    style: Style,
    socks: Option<SocketAddr>,
    http: Option<SocketAddr>,
    auth: bool,
    relay: &str,
) {
    let mut lines = Vec::new();
    if let Some(address) = socks {
        let auth = if auth { " (user/pass auth)" } else { "" };
        lines.push(format!("→ SOCKS5 {address}{auth}"));
    }
    if let Some(address) = http {
        lines.push(format!("→ HTTP {address}"));
    }
    lines.push(format!("  via {relay}"));
    lines.push(String::new());
    lines.push("Press Ctrl+C to disconnect".to_owned());
    print_panel(style, "railgate proxy active", &lines, &[]);
}

/// Run the CLI command until Ctrl+C or a fatal relay error.
pub async fn run(
    style: Style,
    options: ProxyOptions,
    relay_url: String,
    token: Option<String>,
    reconnect: ReconnectPolicy,
) -> Result<i32> {
    let config = options.resolve(style)?;
    let started = Instant::now();
    let runtime = spawn(config, relay_url, token, reconnect, style).await?;
    let mut status = runtime.status();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let interrupted = tokio::select! {
        _ = &mut ctrl_c => true,
        changed = status.changed() => {
            let _ = changed;
            false
        }
    };
    if interrupted {
        let count = runtime.connections();
        runtime.shutdown().await;
        print_proxy_summary(count, started.elapsed());
        Ok(0)
    } else {
        let fatal = runtime.fatal();
        runtime.shutdown().await;
        Ok(if fatal { 1 } else { 0 })
    }
}

fn print_proxy_summary(count: u64, elapsed: Duration) {
    let noun = if count == 1 {
        "connection"
    } else {
        "connections"
    };
    println!();
    println!();
    println!(
        "  Proxy closed. {count} {noun} served over {}.",
        format_elapsed(elapsed)
    );
    println!();
}

async fn accept_socks(
    listener: TcpListener,
    session: Arc<ConnectSession>,
    style: Style,
    auth: Option<ProxyAuth>,
    connections: Arc<AtomicU64>,
) {
    loop {
        match listener.accept().await {
            Ok((socket, _)) => {
                connections.fetch_add(1, Ordering::Relaxed);
                let session = session.clone();
                let auth = auth.clone();
                tokio::spawn(async move {
                    let _ = handle_socks(socket, session, auth, style).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

async fn accept_http(
    listener: TcpListener,
    session: Arc<ConnectSession>,
    style: Style,
    connections: Arc<AtomicU64>,
) {
    loop {
        match listener.accept().await {
            Ok((socket, _)) => {
                connections.fetch_add(1, Ordering::Relaxed);
                let session = session.clone();
                tokio::spawn(async move {
                    let _ = handle_http(socket, session, style).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

// ── SOCKS5 ──────────────────────────────────────────────────────────────────

async fn handle_socks(
    mut client: TcpStream,
    session: Arc<ConnectSession>,
    auth: Option<ProxyAuth>,
    style: Style,
) -> io::Result<()> {
    if socks_greet(&mut client, auth.as_ref()).await.is_err() {
        return Ok(());
    }
    let request = match socks_read_request(&mut client).await {
        Ok(request) => request,
        Err(error) => {
            let _ = socks_reply(&mut client, error.reply).await;
            if let Some(target) = error.target {
                log_connection(style, "SOCKS", &target, "denied");
            }
            return Ok(());
        }
    };

    match session.dial(&request.target).await {
        Ok(mut remote) => {
            let _ = socks_reply(&mut client, 0x00).await;
            log_connection(style, "SOCKS", &request.target, "ok");
            let _ = copy_bidirectional(&mut client, &mut remote).await;
        }
        Err(error) => {
            let _ = socks_reply(&mut client, socks_reply_code(&error)).await;
            let outcome = match error {
                ConnectError::Denied(_) => "denied",
                _ => "failed",
            };
            log_connection(style, "SOCKS", &request.target, outcome);
        }
    }
    Ok(())
}

async fn socks_greet<S>(stream: &mut S, auth: Option<&ProxyAuth>) -> io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).await?;
    if header[0] != SOCKS_VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not SOCKS5"));
    }
    let mut methods = vec![0u8; header[1] as usize];
    stream.read_exact(&mut methods).await?;

    let wanted = if auth.is_some() { 0x02 } else { 0x00 };
    if !methods.contains(&wanted) {
        stream.write_all(&[SOCKS_VERSION, 0xff]).await?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "no acceptable SOCKS auth method",
        ));
    }
    stream.write_all(&[SOCKS_VERSION, wanted]).await?;

    if let Some(auth) = auth {
        let mut version = [0u8; 1];
        stream.read_exact(&mut version).await?;
        let mut user_len = [0u8; 1];
        stream.read_exact(&mut user_len).await?;
        let mut user = vec![0u8; user_len[0] as usize];
        stream.read_exact(&mut user).await?;
        let mut pass_len = [0u8; 1];
        stream.read_exact(&mut pass_len).await?;
        let mut password = vec![0u8; pass_len[0] as usize];
        stream.read_exact(&mut password).await?;
        let user = String::from_utf8_lossy(&user);
        let password = String::from_utf8_lossy(&password);
        let ok = version[0] == 1 && auth.matches(&user, &password);
        stream.write_all(&[1, if ok { 0 } else { 1 }]).await?;
        if !ok {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bad SOCKS credentials",
            ));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct SocksRequest {
    target: String,
}

#[derive(Debug)]
struct SocksRequestError {
    reply: u8,
    target: Option<String>,
}

async fn socks_read_request<S>(stream: &mut S) -> Result<SocksRequest, SocksRequestError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|_| SocksRequestError {
            reply: 0x01,
            target: None,
        })?;
    if header[0] != SOCKS_VERSION {
        return Err(SocksRequestError {
            reply: 0x01,
            target: None,
        });
    }
    let command = header[1];
    let host = match header[3] {
        0x01 => {
            let mut bytes = [0u8; 4];
            stream
                .read_exact(&mut bytes)
                .await
                .map_err(|_| SocksRequestError {
                    reply: 0x01,
                    target: None,
                })?;
            Ipv4Addr::from(bytes).to_string()
        }
        0x04 => {
            let mut bytes = [0u8; 16];
            stream
                .read_exact(&mut bytes)
                .await
                .map_err(|_| SocksRequestError {
                    reply: 0x01,
                    target: None,
                })?;
            format!("[{}]", Ipv6Addr::from(bytes))
        }
        0x03 => {
            let mut length = [0u8; 1];
            stream
                .read_exact(&mut length)
                .await
                .map_err(|_| SocksRequestError {
                    reply: 0x01,
                    target: None,
                })?;
            if length[0] == 0 {
                return Err(SocksRequestError {
                    reply: 0x08,
                    target: None,
                });
            }
            let mut bytes = vec![0u8; length[0] as usize];
            stream
                .read_exact(&mut bytes)
                .await
                .map_err(|_| SocksRequestError {
                    reply: 0x01,
                    target: None,
                })?;
            String::from_utf8(bytes).map_err(|_| SocksRequestError {
                reply: 0x08,
                target: None,
            })?
        }
        _ => {
            return Err(SocksRequestError {
                reply: 0x08,
                target: None,
            })
        }
    };
    let mut port = [0u8; 2];
    stream
        .read_exact(&mut port)
        .await
        .map_err(|_| SocksRequestError {
            reply: 0x01,
            target: None,
        })?;
    let target = format!("{host}:{}", u16::from_be_bytes(port));
    if command != 0x01 {
        return Err(SocksRequestError {
            reply: 0x07,
            target: Some(target),
        });
    }
    Ok(SocksRequest { target })
}

async fn socks_reply<S>(stream: &mut S, code: u8) -> io::Result<()>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    stream
        .write_all(&[SOCKS_VERSION, code, 0, 0x01, 0, 0, 0, 0, 0, 0])
        .await
}

fn socks_reply_code(error: &ConnectError) -> u8 {
    match error {
        ConnectError::Denied(_) => 0x02,
        ConnectError::Unreachable(_) => 0x04,
        ConnectError::General(_) => 0x01,
    }
}

// ── HTTP proxy ──────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum ParsedHttp {
    Connect {
        target: String,
    },
    Forward {
        method: String,
        version: String,
        path: String,
        host: String,
        dial_target: String,
        headers: Vec<(String, String)>,
    },
}

async fn handle_http(
    mut client: TcpStream,
    session: Arc<ConnectSession>,
    style: Style,
) -> io::Result<()> {
    let (head, leftover) = match read_http_head(&mut client).await {
        Ok(head) => head,
        Err(_) => return Ok(()),
    };
    let request = match parse_http_head(&head) {
        Ok(request) => request,
        Err(error) => {
            let _ = send_http_error(&mut client, error.status, &error.message).await;
            return Ok(());
        }
    };

    match request {
        ParsedHttp::Connect { target } => match session.dial(&target).await {
            Ok(mut remote) => {
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                if !leftover.is_empty() {
                    remote.write_all(&leftover).await?;
                }
                log_connection(style, "HTTP", &target, "ok");
                let _ = copy_bidirectional(&mut client, &mut remote).await;
            }
            Err(error) => {
                let status = if matches!(error, ConnectError::Denied(_)) {
                    403
                } else {
                    502
                };
                let _ = send_http_error(&mut client, status, error.message()).await;
                let outcome = if matches!(error, ConnectError::Denied(_)) {
                    "denied"
                } else {
                    "failed"
                };
                log_connection(style, "HTTP", &target, outcome);
            }
        },
        ParsedHttp::Forward {
            method,
            version,
            path,
            host,
            dial_target,
            headers,
        } => match session.dial(&dial_target).await {
            Ok(mut remote) => {
                let mut upstream = format!("{method} {path} {version}\r\n");
                let mut has_host = false;
                for (name, value) in headers {
                    if name.eq_ignore_ascii_case("proxy-connection")
                        || name.eq_ignore_ascii_case("connection")
                        || name.eq_ignore_ascii_case("keep-alive")
                    {
                        continue;
                    }
                    if name.eq_ignore_ascii_case("host") {
                        has_host = true;
                    }
                    upstream.push_str(&format!("{name}: {value}\r\n"));
                }
                if !has_host {
                    upstream.push_str(&format!("Host: {host}\r\n"));
                }
                upstream.push_str("Connection: close\r\n\r\n");
                remote.write_all(upstream.as_bytes()).await?;
                if !leftover.is_empty() {
                    remote.write_all(&leftover).await?;
                }
                log_connection(style, "HTTP", &dial_target, "ok");
                let _ = copy_bidirectional(&mut client, &mut remote).await;
            }
            Err(error) => {
                let status = if matches!(error, ConnectError::Denied(_)) {
                    403
                } else {
                    502
                };
                let _ = send_http_error(&mut client, status, error.message()).await;
                let outcome = if matches!(error, ConnectError::Denied(_)) {
                    "denied"
                } else {
                    "failed"
                };
                log_connection(style, "HTTP", &dial_target, outcome);
            }
        },
    }
    Ok(())
}

#[derive(Debug)]
struct HttpParseError {
    status: u16,
    message: String,
}

fn parse_http_head(head: &[u8]) -> Result<ParsedHttp, HttpParseError> {
    let text = std::str::from_utf8(head).map_err(|_| HttpParseError {
        status: 400,
        message: "request headers are not UTF-8".into(),
    })?;
    let text = text.strip_suffix("\r\n\r\n").unwrap_or(text);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or_else(|| HttpParseError {
        status: 400,
        message: "missing request method".into(),
    })?;
    let target = parts.next().ok_or_else(|| HttpParseError {
        status: 400,
        message: "missing request target".into(),
    })?;
    let version = parts.next().unwrap_or("HTTP/1.1");
    let headers: Vec<(String, String)> = lines
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect();

    if method.eq_ignore_ascii_case("CONNECT") {
        crate::project::validate_host_port(target).map_err(|error| HttpParseError {
            status: 400,
            message: error.to_string(),
        })?;
        return Ok(ParsedHttp::Connect {
            target: target.to_owned(),
        });
    }

    if !target.starts_with("http://") {
        return Err(HttpParseError {
            status: 400,
            message: "proxy expects CONNECT or an absolute http:// URL".into(),
        });
    }
    let rest = &target[7..];
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(HttpParseError {
            status: 400,
            message: "absolute URL has no host".into(),
        });
    }
    let dial_target = if authority_has_port(authority) {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    Ok(ParsedHttp::Forward {
        method: method.to_owned(),
        version: version.to_owned(),
        path: path.to_owned(),
        host: authority.to_owned(),
        dial_target,
        headers,
    })
}

fn authority_has_port(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest
            .find(']')
            .map(|end| rest[end + 1..].starts_with(':'))
            .unwrap_or(false);
    }
    authority
        .rsplit_once(':')
        .map(|(_, port)| !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()))
        .unwrap_or(false)
}

async fn read_http_head(stream: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client closed before sending headers",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let split = index + 4;
            let leftover = buffer.split_off(split);
            return Ok((buffer, leftover));
        }
        if buffer.len() > MAX_HTTP_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
    }
}

async fn send_http_error(stream: &mut TcpStream, status: u16, message: &str) -> io::Result<()> {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        501 => "Not Implemented",
        _ => "Bad Gateway",
    };
    let body = format!("{message}\n");
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

fn log_connection(style: Style, protocol: &str, target: &str, outcome: &str) {
    let colored = match outcome {
        "ok" => style.green(outcome),
        "denied" => style.yellow(outcome),
        _ => style.red(outcome),
    };
    println!(
        "  {}  {}  → {}  {}",
        style.dim(&timestamp()),
        style.cyan(protocol),
        target,
        colored
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn socks_parses_ipv4_domain_and_ipv6_targets() {
        let cases: [(&[u8], &str); 3] = [
            (&[5, 1, 0, 1, 127, 0, 0, 1, 0, 80], "127.0.0.1:80"),
            (
                &[
                    5, 1, 0, 3, 11, b'e', b'x', b'a', b'm', b'p', b'l', b'e', b'.', b'c', b'o',
                    b'm', 1, 187,
                ],
                "example.com:443",
            ),
            (
                &[
                    5, 1, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 80,
                ],
                "[::1]:80",
            ),
        ];
        for (request, expected) in cases {
            let (mut client, mut server) = duplex(1024);
            client.write_all(request).await.unwrap();
            let parsed = socks_read_request(&mut server).await.unwrap();
            assert_eq!(parsed.target, expected);
        }
    }

    #[tokio::test]
    async fn socks_rejects_bind_with_command_not_supported() {
        let (mut client, mut server) = duplex(1024);
        client
            .write_all(&[5, 2, 0, 1, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();
        let error = socks_read_request(&mut server).await.unwrap_err();
        assert_eq!(error.reply, 0x07);
        assert_eq!(error.target.as_deref(), Some("127.0.0.1:80"));
    }

    #[tokio::test]
    async fn socks_negotiates_username_password() {
        let auth = ProxyAuth {
            user: "user".into(),
            password: "pass".into(),
        };
        let (mut client, mut server) = duplex(1024);
        client
            .write_all(&[
                5, 2, 0, 2, // greeting, no-auth and user/pass
                1, 4, b'u', b's', b'e', b'r', 4, b'p', b'a', b's', b's',
            ])
            .await
            .unwrap();
        socks_greet(&mut server, Some(&auth)).await.unwrap();
        let mut selection = [0u8; 2];
        client.read_exact(&mut selection).await.unwrap();
        assert_eq!(selection, [5, 2]);
        let mut auth_reply = [0u8; 2];
        client.read_exact(&mut auth_reply).await.unwrap();
        assert_eq!(auth_reply, [1, 0]);
    }

    #[tokio::test]
    async fn socks_rejects_bad_credentials() {
        let auth = ProxyAuth {
            user: "user".into(),
            password: "pass".into(),
        };
        let (mut client, mut server) = duplex(1024);
        client
            .write_all(&[
                5, 1, 2, 1, 4, b'u', b's', b'e', b'r', 4, b'n', b'o', b'p', b'e',
            ])
            .await
            .unwrap();
        assert!(socks_greet(&mut server, Some(&auth)).await.is_err());
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [5, 2]);
        let mut auth_reply = [0u8; 2];
        client.read_exact(&mut auth_reply).await.unwrap();
        assert_eq!(auth_reply, [1, 1]);
    }

    #[test]
    fn parses_http_connect_and_absolute_form() {
        let head = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n";
        match parse_http_head(head).unwrap() {
            ParsedHttp::Connect { target } => assert_eq!(target, "example.com:443"),
            other => panic!("unexpected: {other:?}"),
        }

        let head = b"GET http://127.0.0.1:8080/api?q=1 HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n";
        match parse_http_head(head).unwrap() {
            ParsedHttp::Forward {
                method,
                path,
                dial_target,
                host,
                ..
            } => {
                assert_eq!(method, "GET");
                assert_eq!(path, "/api?q=1");
                assert_eq!(dial_target, "127.0.0.1:8080");
                assert_eq!(host, "127.0.0.1:8080");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let head = b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n";
        match parse_http_head(head).unwrap() {
            ParsedHttp::Forward { dial_target, .. } => assert_eq!(dial_target, "example.com:80"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn non_loopback_bind_requires_allow_lan() {
        let style = Style { color: false };
        let options = ProxyOptions {
            socks5: Some("0.0.0.0:1080".to_owned()),
            ..ProxyOptions::default()
        };
        assert!(options.resolve(style).is_err());

        let options = ProxyOptions {
            socks5: Some("127.0.0.1:1080".to_owned()),
            http: Some("127.0.0.1:8080".to_owned()),
            ..ProxyOptions::default()
        };
        let config = options.resolve(style).unwrap();
        assert_eq!(config.socks5.unwrap().port(), 1080);
        assert_eq!(config.http.unwrap().port(), 8080);
    }

    #[test]
    fn maps_connect_errors_to_socks_codes() {
        assert_eq!(socks_reply_code(&ConnectError::Denied("x".into())), 0x02);
        assert_eq!(
            socks_reply_code(&ConnectError::Unreachable("x".into())),
            0x04
        );
        assert_eq!(socks_reply_code(&ConnectError::General("x".into())), 0x01);
    }

    #[test]
    fn parses_proxy_auth() {
        let auth = ProxyAuth::parse("user:pa:ss").unwrap();
        assert_eq!(auth.user, "user");
        assert_eq!(auth.password, "pa:ss");
        assert!(ProxyAuth::parse("nocolon").is_err());
        assert!(ProxyAuth::parse(":pass").is_err());
    }
}
