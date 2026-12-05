//! railgate tunnel client.
//!
//! This crate is the library half of `railgate http`, `railgate tcp` and
//! `railgate connect`; it owns the relay session and the local byte pipes but
//! never parses CLI arguments or prints anything. The `railgate` binary drives
//! it through [`ClientEvent`]s.
//!
//! # Entry points
//!
//! - [`run`] exposes one or more local services through the relay
//!   ([`LocalTunnel`]s). Inbound relay streams are matched to a tunnel by
//!   [`railgate_proto::StreamOpen::Http`]/[`railgate_proto::TunnelSpec::id`]
//!   and piped verbatim to that tunnel's `target` (`host:port`). HTTP bytes are
//!   never parsed: the relay is the HTTP proxy, this side is a byte pipe.
//! - [`run_connect`] listens locally and forwards every accepted connection to
//!   a target reachable *from the relay* using
//!   [`railgate_proto::StreamOpen::Connect`].
//! - [`ConnectSession`] exposes the same relay session as a reusable dialer
//!   (`dial(target)`), which the CLI's forward proxy uses without binding a
//!   fixed local target.
//!
//! Both functions take an [`mpsc::Sender`] for [`ClientEvent`]s and a
//! `shutdown` future. When `shutdown` resolves the WebSocket is closed cleanly
//! and the function returns `Ok(())`.
//!
//! # Relay URLs
//!
//! `relay_url` may be `ws://host[:port]`, `wss://host[:port]`,
//! `http://host[:port]` or `https://host[:port]` (a missing scheme means
//! `ws://`); `http(s)` is mapped to `ws(s)`. The v3 connect path
//! [`railgate_proto::V3_CONNECT_PATH`] is appended unless it is already there.
//! A token, when present, is sent as `Authorization: Bearer <token>`.
//!
//! # Failures
//!
//! Transport failures (connect refused, connection lost, registration timeout)
//! are retried with exponential backoff and jitter (see [`ReconnectPolicy`]);
//! every failure produces [`ClientEvent::Disconnected`]. Conditions the user
//! cannot fix by waiting — an HTTP 401 or a relay `Error` before registration —
//! produce [`ClientEvent::Fatal`] and [`run`]/[`run_connect`] return `Ok(())`
//! without retrying (the event is the report; the caller decides whether that
//! is a failure). Invalid configuration (an unparseable relay URL, duplicate
//! tunnel ids, an empty target) returns `Err` immediately.
//!
//! [`run_connect`] emits [`ClientEvent::Listening`] once its local listener is
//! bound, which is how callers learn the ephemeral port when binding
//! `127.0.0.1:0`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{bail, Context as _};
use futures::task::AtomicWaker;
use railgate_proto::{
    read_frame, write_frame, ClientControl, ConnectReply, FrameError, Mux, MuxConfig, MuxIncoming,
    MuxStream, RegisteredTunnel, RelayControl, RelayInfo, RequestLog, Side, StreamOpen, TunnelKind,
    TunnelSpec, WsByteStream, PROTOCOL_VERSION, V3_CONNECT_PATH,
};
use tokio::io::{copy_bidirectional_with_sizes, AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::{
    connect_async_tls_with_config, Connector, MaybeTlsStream, WebSocketStream,
};

pub mod inspect;

pub use inspect::{start as start_inspector, Inspector, InspectorHandle};

/// How often we send a control `Ping`.
const PING_INTERVAL: Duration = Duration::from_secs(15);
/// How long we tolerate hearing no control frame before treating the session
/// as dead (3 missed ping rounds).
const CONTROL_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// How long the relay gets to answer `Register`.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(15);
/// Per-direction copy buffer, matching the relay's data plane.
const COPY_BUF: usize = 64 * 1024;

// ── Configuration ───────────────────────────────────────────────────────────

/// One local service to expose.
#[derive(Debug, Clone)]
pub struct LocalTunnel {
    /// What the relay should expose (`id`, kind, requested name, force).
    pub spec: TunnelSpec,
    /// Local `host:port` to pipe bytes to, e.g. `"localhost:3000"`.
    pub target: String,
    /// Optional local traffic inspector; `None` is the zero-cost path.
    pub inspect: Option<Arc<inspect::Inspector>>,
}

impl LocalTunnel {
    fn new(spec: TunnelSpec, target: impl Into<String>) -> Self {
        Self {
            spec,
            target: target.into(),
            inspect: None,
        }
    }

    /// An HTTP tunnel. `id` is the session-local key the relay echoes back;
    /// `target` is `host:port` of the local dev server.
    pub fn http(id: impl Into<String>, target: impl Into<String>) -> Self {
        Self::new(
            TunnelSpec {
                id: id.into(),
                kind: TunnelKind::Http {
                    host_header: None,
                    basic_auth: None,
                    allow_ips: Vec::new(),
                },
                name: None,
                force: false,
            },
            target,
        )
    }

    /// A TCP tunnel. `target` is `host:port` of the local TCP service.
    pub fn tcp(id: impl Into<String>, target: impl Into<String>) -> Self {
        Self::new(
            TunnelSpec {
                id: id.into(),
                kind: TunnelKind::Tcp {
                    remote_port: None,
                    allow_ips: Vec::new(),
                },
                name: None,
                force: false,
            },
            target,
        )
    }

    /// Request a specific public name / subdomain.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.spec.name = Some(name.into());
        self
    }

    /// Ask the relay to evict a live tunnel holding the requested name.
    pub fn with_force(mut self, force: bool) -> Self {
        self.spec.force = force;
        self
    }

    /// Tee HTTP bytes for this tunnel into an inspector.
    pub fn with_inspector(mut self, inspector: Arc<inspect::Inspector>) -> Self {
        self.inspect = Some(inspector);
        self
    }

    /// Require HTTP basic auth (`user:password`) for visitors.
    pub fn with_basic_auth(mut self, credentials: impl Into<String>) -> Self {
        if let TunnelKind::Http { basic_auth, .. } = &mut self.spec.kind {
            *basic_auth = Some(credentials.into());
        }
        self
    }

    /// Add a visitor IP allowlist entry (CIDR). Repeatable.
    pub fn with_allow_ip(mut self, cidr: impl Into<String>) -> Self {
        match &mut self.spec.kind {
            TunnelKind::Http { allow_ips, .. } | TunnelKind::Tcp { allow_ips, .. } => {
                allow_ips.push(cidr.into());
            }
        }
        self
    }
}

/// Reconnect behaviour, matching `cli/src/index.ts`.
#[derive(Debug, Clone)]
pub struct ReconnectPolicy {
    /// Delay before the first retry; doubled for each consecutive failure.
    pub base_delay: Duration,
    /// Upper bound for the exponential part of the delay.
    pub max_delay: Duration,
    /// Maximum consecutive reconnect attempts after a lost session. The
    /// counter resets on every successful registration.
    pub max_attempts: u32,
    /// Extra delay as a fraction of the backoff (0.0–1.0). The Node client
    /// uses 0.3; set to 0.0 for deterministic tests.
    pub jitter: f64,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            max_attempts: 10,
            jitter: 0.3,
        }
    }
}

impl ReconnectPolicy {
    /// `reconnect` is 1-based: the delay before the first retry is
    /// `base_delay`, then doubling up to `max_delay`, plus jitter.
    fn delay(&self, reconnect: u32) -> Duration {
        let exp = reconnect.saturating_sub(1).min(20) as i32;
        let base = self.base_delay.as_secs_f64() * 2f64.powi(exp);
        let capped = base.min(self.max_delay.as_secs_f64());
        let jitter = capped * self.jitter.clamp(0.0, 1.0) * rand::random::<f64>();
        Duration::from_secs_f64(capped + jitter)
    }
}

/// Configuration for [`run`].
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Relay origin, e.g. `wss://relay.example.com` or `http://localhost:8080`.
    pub relay_url: String,
    /// Relay token; omitted means open mode.
    pub token: Option<String>,
    /// Services to expose. `spec.id` must be unique within the session.
    pub tunnels: Vec<LocalTunnel>,
    pub reconnect: ReconnectPolicy,
    /// Extra PEM CA to trust for a private/self-signed relay (`RAILGATE_CA_FILE`).
    pub ca_file: Option<PathBuf>,
}

impl ClientConfig {
    pub fn new(relay_url: impl Into<String>, tunnels: Vec<LocalTunnel>) -> Self {
        Self {
            relay_url: relay_url.into(),
            token: None,
            tunnels,
            reconnect: ReconnectPolicy::default(),
            ca_file: None,
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
}

/// Configuration for [`run_connect`].
#[derive(Debug, Clone)]
pub struct ConnectConfig {
    /// Relay origin; see [`ClientConfig::relay_url`].
    pub relay_url: String,
    pub token: Option<String>,
    /// Target to reach from the relay's network, `host:port`.
    pub target: String,
    /// Local listener address. Use port 0 for an ephemeral port and read it
    /// from [`ClientEvent::Listening`].
    pub listen: SocketAddr,
    pub reconnect: ReconnectPolicy,
    /// Extra PEM CA to trust for a private/self-signed relay.
    pub ca_file: Option<PathBuf>,
}

impl ConnectConfig {
    pub fn new(
        relay_url: impl Into<String>,
        target: impl Into<String>,
        listen: SocketAddr,
    ) -> Self {
        Self {
            relay_url: relay_url.into(),
            token: None,
            target: target.into(),
            listen,
            reconnect: ReconnectPolicy::default(),
            ca_file: None,
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
}

/// Configuration for a reusable [`ConnectSession`] (proxy/dialer mode).
#[derive(Debug, Clone)]
pub struct ConnectSessionConfig {
    pub relay_url: String,
    pub token: Option<String>,
    pub reconnect: ReconnectPolicy,
    /// Extra PEM CA to trust for a private/self-signed relay.
    pub ca_file: Option<PathBuf>,
}

impl ConnectSessionConfig {
    pub fn new(relay_url: impl Into<String>) -> Self {
        Self {
            relay_url: relay_url.into(),
            token: None,
            reconnect: ReconnectPolicy::default(),
            ca_file: None,
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
}

/// Why a [`ConnectSession::dial`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// The relay's connect allowlist (or disabled feature) refused the target.
    Denied(String),
    /// The relay could not reach the target (DNS, refused, timeout).
    Unreachable(String),
    /// Session/protocol failure.
    General(String),
}

impl ConnectError {
    pub fn message(&self) -> &str {
        match self {
            ConnectError::Denied(message)
            | ConnectError::Unreachable(message)
            | ConnectError::General(message) => message,
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ConnectError {}

/// A long-lived reverse-connect session that can dial arbitrary targets via
/// the relay. Used by forward proxies; [`run_connect`] remains the local
/// listener variant.
pub struct ConnectSession {
    dial_tx: mpsc::Sender<DialRequest>,
    stop: watch::Sender<bool>,
    task: StdMutex<Option<JoinHandle<()>>>,
}

struct DialRequest {
    target: String,
    reply: oneshot::Sender<Result<MuxStream, ConnectError>>,
}

impl ConnectSession {
    /// Connect (and keep reconnecting) without binding a local listener.
    pub fn start(
        cfg: ConnectSessionConfig,
        events: mpsc::Sender<ClientEvent>,
    ) -> anyhow::Result<Self> {
        let ws_url = normalize_ws_url(&cfg.relay_url)?;
        let (dial_tx, dial_rx) = mpsc::channel(128);
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(proxy_session_loop(
            ws_url,
            cfg.token,
            cfg.ca_file,
            cfg.reconnect,
            dial_rx,
            events,
            stop_rx,
        ));
        Ok(Self {
            dial_tx,
            stop: stop_tx,
            task: StdMutex::new(Some(task)),
        })
    }

    /// Open a relay-side connection to `target` (`host:port`).
    pub async fn dial(&self, target: &str) -> Result<MuxStream, ConnectError> {
        let target = target.trim().to_owned();
        if target.is_empty() {
            return Err(ConnectError::General("empty connect target".into()));
        }
        let (reply, response) = oneshot::channel();
        if self
            .dial_tx
            .send(DialRequest { target, reply })
            .await
            .is_err()
        {
            return Err(ConnectError::General("connect session is closed".into()));
        }
        match tokio::time::timeout(Duration::from_secs(30), response).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ConnectError::General(
                "connect session closed while dialing".into(),
            )),
            Err(_) => Err(ConnectError::Unreachable(
                "relay did not answer the connect request within 30s".into(),
            )),
        }
    }

    /// Stop the session and wait for its reconnect task.
    pub async fn shutdown(&self) {
        let _ = self.stop.send(true);
        let task = self
            .task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

async fn proxy_session_loop(
    ws_url: String,
    token: Option<String>,
    ca_file: Option<PathBuf>,
    policy: ReconnectPolicy,
    mut dial_rx: mpsc::Receiver<DialRequest>,
    events: mpsc::Sender<ClientEvent>,
    stop: watch::Receiver<bool>,
) {
    let mut tunnels: Vec<LocalTunnel> = Vec::new();
    let notice_seen = Arc::new(StdMutex::new(HashSet::new()));
    let mut attempt: u32 = 0;
    let mut reconnects: u32 = 0;

    loop {
        attempt += 1;
        let _ = events.send(ClientEvent::Connecting { attempt }).await;
        let shutdown = wait_for_stop(stop.clone());
        tokio::pin!(shutdown);
        let attempt_result = connect_session(
            &ws_url,
            token.as_deref(),
            ca_file.as_deref(),
            &mut tunnels,
            &notice_seen,
            &events,
            &mut shutdown,
        )
        .await;

        match attempt_result {
            Ok(parts) => {
                reconnects = 0;
                match run_proxy_session(parts, &mut dial_rx, &events, &mut shutdown).await {
                    SessionEnd::Shutdown => return,
                    SessionEnd::Lost(reason) => {
                        let _ = events.send(ClientEvent::Disconnected { reason }).await;
                    }
                }
            }
            Err(AttemptError::Shutdown) => return,
            Err(AttemptError::Fatal(message)) => {
                let _ = events.send(ClientEvent::Fatal { message }).await;
                return;
            }
            Err(AttemptError::Retry(reason)) => {
                let _ = events.send(ClientEvent::Disconnected { reason }).await;
            }
        }

        reconnects += 1;
        if reconnects > policy.max_attempts {
            let _ = events
                .send(ClientEvent::Fatal {
                    message: format!(
                        "relay unreachable after {} reconnect attempts; check that the relay                          is running and reachable at {ws_url}",
                        policy.max_attempts
                    ),
                })
                .await;
            return;
        }
        let delay = policy.delay(reconnects);
        tokio::select! {
            _ = wait_for_stop(stop.clone()) => return,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

async fn wait_for_stop(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

async fn run_proxy_session<S>(
    parts: SessionParts,
    dial_rx: &mut mpsc::Receiver<DialRequest>,
    events: &mpsc::Sender<ClientEvent>,
    shutdown: &mut S,
) -> SessionEnd
where
    S: Future + Unpin,
{
    let SessionParts {
        mux,
        mut incoming,
        mut control,
        closer,
    } = parts;

    let outcome = tokio::select! {
        _ = &mut *shutdown => SessionEnd::Shutdown,
        end = &mut control => end.unwrap_or_else(|error| {
            SessionEnd::Lost(format!("control task failed: {error}"))
        }),
        _ = drain_incoming(&mut incoming) => {
            SessionEnd::Lost("relay closed the session".into())
        },
        _ = serve_dials(mux.clone(), dial_rx, events.clone()) => {
            SessionEnd::Lost("dial channel closed".into())
        },
    };

    closer.close();
    if matches!(outcome, SessionEnd::Shutdown) {
        let _ = tokio::time::timeout(Duration::from_secs(1), mux.closed()).await;
    }
    control.abort();
    outcome
}

async fn serve_dials(
    mux: Mux,
    dial_rx: &mut mpsc::Receiver<DialRequest>,
    _events: mpsc::Sender<ClientEvent>,
) {
    while let Some(request) = dial_rx.recv().await {
        let mux = mux.clone();
        tokio::spawn(async move {
            let result = open_connect_stream(&mux, &request.target).await;
            let _ = request.reply.send(result);
        });
    }
}

async fn open_connect_stream(mux: &Mux, target: &str) -> Result<MuxStream, ConnectError> {
    let mut stream = mux
        .open()
        .await
        .map_err(|error| ConnectError::General(format!("session is unavailable: {error}")))?;
    write_frame(
        &mut stream,
        &StreamOpen::Connect {
            target: target.to_owned(),
        },
    )
    .await
    .map_err(|error| ConnectError::General(format!("could not send connect request: {error}")))?;
    let reply = match read_frame::<_, ConnectReply>(&mut stream).await {
        Ok(Some(reply)) => reply,
        Ok(None) => {
            return Err(ConnectError::General(
                "relay closed the connect stream".into(),
            ))
        }
        Err(error) => {
            return Err(ConnectError::General(format!(
                "invalid connect reply: {error}"
            )))
        }
    };
    if !reply.ok {
        let message = reply
            .error
            .unwrap_or_else(|| "relay refused the connection".into());
        return Err(classify_relay_connect_error(&message));
    }
    Ok(stream)
}

fn classify_relay_connect_error(message: &str) -> ConnectError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("not allowed")
        || lower.contains("allow")
        || lower.contains("disabled")
        || lower.contains("denied")
    {
        ConnectError::Denied(message.to_owned())
    } else if lower.contains("could not connect")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("refused")
        || lower.contains("unreachable")
        || lower.contains("resolve")
    {
        ConnectError::Unreachable(message.to_owned())
    } else {
        ConnectError::General(message.to_owned())
    }
}

// ── Events ──────────────────────────────────────────────────────────────────

/// Everything the binary crate needs to render progress. Never printed here.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// About to dial the relay. `attempt` starts at 1 and increases across
    /// the lifetime of the call (it is not reset by a successful
    /// registration; the backoff counter is).
    Connecting { attempt: u32 },
    /// Registration succeeded. `tunnels` carries the relay-assigned names and
    /// public URLs; the client remembers them for reconnects.
    Registered {
        relay: RelayInfo,
        tunnels: Vec<RegisteredTunnel>,
    },
    /// A completed HTTP exchange, forwarded from the relay's control stream.
    Request(RequestLog),
    /// The relay accepted an inbound TCP connection for a TCP tunnel. Emitted
    /// before the local target is dialled, so callers can log/count accepted
    /// connections even when the target is down.
    TcpConnection {
        tunnel: String,
        /// Visitor address as reported by the relay, when known.
        peer: Option<String>,
    },
    /// [`run_connect`] accepted a local connection and will forward it to the
    /// relay-side target. Emitted before the relay dials anything.
    ConnectOpen { target: String },
    /// One advisory, deduplicated by `code` (or message when `code` is
    /// absent) for the lifetime of the call.
    Notice {
        message: String,
        code: Option<String>,
    },
    /// The relay reported an error after registration (e.g. one tunnel was
    /// evicted). Not fatal to the session.
    RelayError {
        message: String,
        code: Option<String>,
        tunnel_id: Option<String>,
    },
    /// The local target could not be dialled. Emitted once per outage; see
    /// [`ClientEvent::LocalRecovered`].
    LocalUnreachable {
        tunnel: String,
        target: String,
        error: String,
    },
    /// A connection to the local target succeeded after an outage.
    LocalRecovered { tunnel: String, target: String },
    /// The session ended (or an attempt failed) and will be retried.
    Disconnected { reason: String },
    /// [`run_connect`] bound its local listener.
    Listening { addr: SocketAddr },
    /// A connection accepted by [`run_connect`] could not be forwarded.
    ConnectFailed { target: String, error: String },
    /// Unrecoverable: authentication failure, relay `Error` before
    /// registration, or reconnect attempts exhausted. No retry follows.
    Fatal { message: String },
}

// ── Public entry points ─────────────────────────────────────────────────────

/// Run an exposing session until `shutdown` resolves.
///
/// See the crate docs for URL forms, retry semantics and return values.
pub async fn run(
    cfg: ClientConfig,
    events: mpsc::Sender<ClientEvent>,
    shutdown: impl Future,
) -> anyhow::Result<()> {
    let ws_url = normalize_ws_url(&cfg.relay_url)?;
    validate_tunnels(&cfg.tunnels)?;

    let map: Arc<HashMap<String, LocalTunnel>> = Arc::new(
        cfg.tunnels
            .iter()
            .map(|t| (t.spec.id.clone(), t.clone()))
            .collect(),
    );
    let mut tunnels = cfg.tunnels;
    let notice_seen = Arc::new(StdMutex::new(HashSet::new()));
    let mode = SessionMode::Tunnels(map);

    tokio::pin!(shutdown);
    run_loop(
        &ws_url,
        cfg.token.as_deref(),
        cfg.ca_file.as_deref(),
        &cfg.reconnect,
        &mut tunnels,
        &mode,
        &notice_seen,
        &events,
        &mut shutdown,
    )
    .await
}

/// Run a reverse-connect listener until `shutdown` resolves.
///
/// Every accepted local connection opens a `Connect` stream on the shared
/// relay session; the relay dials `target` from its own network and replies
/// with [`ConnectReply`]. Emits [`ClientEvent::Listening`] once bound.
pub async fn run_connect(
    cfg: ConnectConfig,
    events: mpsc::Sender<ClientEvent>,
    shutdown: impl Future,
) -> anyhow::Result<()> {
    if cfg.target.trim().is_empty() {
        bail!("connect target must be `host:port`");
    }
    let ws_url = normalize_ws_url(&cfg.relay_url)?;
    let listener = TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("failed to bind {}", cfg.listen))?;
    let addr = listener
        .local_addr()
        .context("failed to read listener address")?;
    let _ = events.send(ClientEvent::Listening { addr }).await;

    // Connect mode registers no tunnels; banner-name memory is unnecessary.
    let mut tunnels: Vec<LocalTunnel> = Vec::new();
    let notice_seen = Arc::new(StdMutex::new(HashSet::new()));
    let mode = SessionMode::Connect {
        listener,
        target: cfg.target,
    };

    tokio::pin!(shutdown);
    run_loop(
        &ws_url,
        cfg.token.as_deref(),
        cfg.ca_file.as_deref(),
        &cfg.reconnect,
        &mut tunnels,
        &mode,
        &notice_seen,
        &events,
        &mut shutdown,
    )
    .await
}

// ── Reconnect driver ────────────────────────────────────────────────────────

enum SessionMode {
    Tunnels(Arc<HashMap<String, LocalTunnel>>),
    Connect {
        listener: TcpListener,
        target: String,
    },
}

#[derive(Debug)]
enum SessionEnd {
    Shutdown,
    Lost(String),
}

#[derive(Debug)]
enum AttemptError {
    /// Report and stop; no retry.
    Fatal(String),
    /// Report and retry with backoff.
    Retry(String),
    /// `shutdown` resolved mid-attempt.
    Shutdown,
}

#[allow(clippy::too_many_arguments)]
async fn run_loop<S>(
    ws_url: &str,
    token: Option<&str>,
    ca_file: Option<&Path>,
    policy: &ReconnectPolicy,
    tunnels: &mut [LocalTunnel],
    mode: &SessionMode,
    notice_seen: &Arc<StdMutex<HashSet<String>>>,
    events: &mpsc::Sender<ClientEvent>,
    shutdown: &mut S,
) -> anyhow::Result<()>
where
    S: Future + Unpin,
{
    let mut attempt: u32 = 0;
    let mut reconnects: u32 = 0;

    loop {
        attempt += 1;
        let _ = events.send(ClientEvent::Connecting { attempt }).await;

        let attempt_result = connect_session(
            ws_url,
            token,
            ca_file,
            tunnels,
            notice_seen,
            events,
            shutdown,
        )
        .await;

        match attempt_result {
            Ok(parts) => {
                // A registered session resets the backoff counter (Node does
                // the same in its `registered` handler).
                reconnects = 0;
                let end = match mode {
                    SessionMode::Tunnels(map) => {
                        run_tunnel_session(parts, map, events, shutdown).await
                    }
                    SessionMode::Connect { listener, target } => {
                        run_connect_session(parts, listener, target, events, shutdown).await
                    }
                };
                match end {
                    SessionEnd::Shutdown => return Ok(()),
                    SessionEnd::Lost(reason) => {
                        let _ = events.send(ClientEvent::Disconnected { reason }).await;
                    }
                }
            }
            Err(AttemptError::Shutdown) => return Ok(()),
            Err(AttemptError::Fatal(message)) => {
                let _ = events.send(ClientEvent::Fatal { message }).await;
                return Ok(());
            }
            Err(AttemptError::Retry(reason)) => {
                let _ = events.send(ClientEvent::Disconnected { reason }).await;
            }
        }

        reconnects += 1;
        if reconnects > policy.max_attempts {
            let _ = events
                .send(ClientEvent::Fatal {
                    message: format!(
                        "relay unreachable after {} reconnect attempts; check that the relay \
                         is running and reachable at {ws_url}",
                        policy.max_attempts
                    ),
                })
                .await;
            return Ok(());
        }

        let delay = policy.delay(reconnects);
        tokio::select! {
            _ = &mut *shutdown => return Ok(()),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

// ── Session establishment ───────────────────────────────────────────────────

struct SessionParts {
    mux: Mux,
    incoming: MuxIncoming,
    control: JoinHandle<SessionEnd>,
    closer: WsCloser,
}

async fn connect_session<S>(
    ws_url: &str,
    token: Option<&str>,
    ca_file: Option<&Path>,
    tunnels: &mut [LocalTunnel],
    notice_seen: &Arc<StdMutex<HashSet<String>>>,
    events: &mpsc::Sender<ClientEvent>,
    shutdown: &mut S,
) -> Result<SessionParts, AttemptError>
where
    S: Future + Unpin,
{
    let mut request = ws_url
        .into_client_request()
        .map_err(|e| AttemptError::Retry(format!("invalid relay URL: {e}")))?;
    request.headers_mut().insert(
        "user-agent",
        HeaderValue::from_static(concat!("railgate-client/", env!("CARGO_PKG_VERSION"))),
    );
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        let value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
            AttemptError::Fatal(
                "token contains characters that are not valid in an HTTP header".into(),
            )
        })?;
        request.headers_mut().insert("authorization", value);
    }

    // `disable_nagle = true`: tunnel traffic is small and latency-sensitive.
    let connector = match tls_connector(ca_file) {
        Ok(connector) => connector,
        Err(err) => return Err(AttemptError::Fatal(err.to_string())),
    };
    let connect = connect_async_tls_with_config(
        request,
        Some(railgate_proto::tunnel_ws_config()),
        true,
        connector,
    );
    let (ws, _response) = tokio::select! {
        _ = &mut *shutdown => return Err(AttemptError::Shutdown),
        result = connect => match result {
            Ok(pair) => pair,
            Err(err) => return Err(classify_connect_error(err)),
        },
    };

    // Dropping `closer` at the end of a failed attempt shuts the WebSocket
    // down (see `Drop for WsCloser`), so the mux driver task and its socket
    // cannot outlive the attempt.
    let (io, closer) = CloseableIo::new(WsByteStream::new(ws));
    let (mux, incoming) = Mux::spawn(io, Side::Client, MuxConfig::default());

    let mut control = mux
        .open()
        .await
        .map_err(|e| AttemptError::Retry(format!("could not open the control stream: {e}")))?;
    write_frame(&mut control, &StreamOpen::Control)
        .await
        .map_err(|e| AttemptError::Retry(format!("could not open the control stream: {e}")))?;

    let specs: Vec<TunnelSpec> = tunnels.iter().map(|t| t.spec.clone()).collect();
    write_frame(
        &mut control,
        &ClientControl::Register {
            protocol_version: PROTOCOL_VERSION,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            tunnels: specs,
        },
    )
    .await
    .map_err(|e| AttemptError::Retry(format!("could not register: {e}")))?;

    // Registration answer. A relay Error before `Registered` is fatal (bad
    // token, name taken, protocol mismatch): retrying cannot help.
    let deadline = tokio::time::Instant::now() + REGISTRATION_TIMEOUT;
    let (relay, assigned) = loop {
        let frame = tokio::select! {
            _ = &mut *shutdown => return Err(AttemptError::Shutdown),
            result = tokio::time::timeout_at(deadline, read_relay_control(&mut control)) => {
                match result {
                    Err(_) => return Err(AttemptError::Retry(
                        "relay did not answer registration in time".into(),
                    )),
                    Ok(Err(e)) => return Err(AttemptError::Retry(format!("control stream failed: {e}"))),
                    Ok(Ok(None)) => return Err(AttemptError::Retry(
                        "relay closed the connection during registration".into(),
                    )),
                    Ok(Ok(Some(frame))) => frame,
                }
            }
        };

        match frame {
            RelayControl::Registered {
                relay,
                tunnels: list,
            } => break (relay, list),
            RelayControl::Error { message, code, .. } => {
                return Err(AttemptError::Fatal(match code {
                    Some(code) => format!("{message} ({code})"),
                    None => message,
                }));
            }
            RelayControl::Ping { nonce } => {
                write_frame(&mut control, &ClientControl::Pong { nonce })
                    .await
                    .map_err(|e| AttemptError::Retry(format!("control write failed: {e}")))?;
            }
            RelayControl::Pong { .. } => {}
            RelayControl::Notice { message, code } => {
                let _ = events.send(ClientEvent::Notice { message, code }).await;
            }
            RelayControl::RequestLog(log) => {
                let _ = events.send(ClientEvent::Request(log)).await;
            }
            RelayControl::RequestLogs { logs } => {
                for log in logs {
                    let _ = events.send(ClientEvent::Request(log)).await;
                }
            }
        }
    };

    // Remember relay-assigned names so reconnects re-claim the same public
    // URLs instead of silently rotating them (Node: `currentSubdomain`).
    for registered in &assigned {
        if registered.name.is_empty() {
            continue;
        }
        if let Some(local) = tunnels.iter_mut().find(|t| t.spec.id == registered.id) {
            local.spec.name = Some(registered.name.clone());
        }
    }

    let _ = events
        .send(ClientEvent::Registered {
            relay,
            tunnels: assigned,
        })
        .await;

    let (reader, writer) = tokio::io::split(control);
    let control = tokio::spawn(control_loop(
        reader,
        writer,
        events.clone(),
        notice_seen.clone(),
    ));

    Ok(SessionParts {
        mux,
        incoming,
        control,
        closer,
    })
}

#[allow(deprecated)] // ring is the musl-friendly provider used by tokio-tungstenite.
fn tls_connector(ca_file: Option<&Path>) -> anyhow::Result<Option<Connector>> {
    let Some(ca_file) = ca_file else {
        return Ok(None);
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let file = std::fs::File::open(ca_file)
        .map_err(|err| anyhow::anyhow!("could not open CA file {}: {err}", ca_file.display()))?;
    for cert in rustls_pemfile::certs(&mut std::io::BufReader::new(file)) {
        roots
            .add(cert?)
            .map_err(|err| anyhow::anyhow!("invalid CA certificate: {err}"))?;
    }
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Some(Connector::Rustls(Arc::new(config))))
}

fn classify_connect_error(err: WsError) -> AttemptError {
    if let WsError::Http(response) = &err {
        if response.status().as_u16() == 401 {
            return AttemptError::Fatal(
                "authentication failed: the relay rejected the token (HTTP 401)".into(),
            );
        }
    }
    AttemptError::Retry(format!("could not connect to relay: {err}"))
}

// ── Control stream ──────────────────────────────────────────────────────────

async fn read_relay_control<R>(reader: &mut R) -> Result<Option<RelayControl>, FrameError>
where
    R: AsyncRead + Unpin,
{
    let Some(body) = railgate_proto::read_frame_bytes(reader).await? else {
        return Ok(None);
    };
    // Request-log batches are the only high-frequency control frame. Parsing
    // them straight into their payload skips serde's internally-tagged-enum
    // buffering (a `Content` tree per field), which callgrind showed at ~22%
    // of client instructions under load. Any other frame, including a single
    // RequestLog, takes the normal decoder.
    if body.starts_with(br#"{"type":"request-logs""#) {
        #[derive(serde::Deserialize)]
        struct RawLogs {
            logs: Vec<RequestLog>,
        }
        if let Ok(raw) = serde_json::from_slice::<RawLogs>(&body) {
            return Ok(Some(RelayControl::RequestLogs { logs: raw.logs }));
        }
    }
    Ok(Some(serde_json::from_slice::<RelayControl>(&body)?))
}

async fn control_loop(
    mut reader: tokio::io::ReadHalf<MuxStream>,
    mut writer: tokio::io::WriteHalf<MuxStream>,
    events: mpsc::Sender<ClientEvent>,
    notice_seen: Arc<StdMutex<HashSet<String>>>,
) -> SessionEnd {
    let mut ticker = tokio::time::interval(PING_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // first tick is immediate; fire the first ping later

    let mut deadline = tokio::time::Instant::now() + CONTROL_IDLE_TIMEOUT;
    let mut nonce: u64 = 0;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                nonce = nonce.wrapping_add(1);
                if let Err(e) = write_frame(&mut writer, &ClientControl::Ping { nonce }).await {
                    return SessionEnd::Lost(format!("control write failed: {e}"));
                }
            }
            frame = tokio::time::timeout_at(deadline, read_relay_control(&mut reader)) => {
                match frame {
                    Err(_) => return SessionEnd::Lost(
                        "relay stopped responding (no control frames for 45s)".into(),
                    ),
                    Ok(Err(e)) => return SessionEnd::Lost(format!("control stream failed: {e}")),
                    Ok(Ok(None)) => return SessionEnd::Lost("relay closed the session".into()),
                    Ok(Ok(Some(frame))) => {
                        deadline = tokio::time::Instant::now() + CONTROL_IDLE_TIMEOUT;
                        match frame {
                            RelayControl::Ping { nonce } => {
                                if let Err(e) = write_frame(&mut writer, &ClientControl::Pong { nonce }).await {
                                    return SessionEnd::Lost(format!("control write failed: {e}"));
                                }
                            }
                            RelayControl::Pong { .. } => {}
                            RelayControl::Notice { message, code } => {
                                if first_notice(&notice_seen, &message, code.as_deref()) {
                                    let _ = events.send(ClientEvent::Notice { message, code }).await;
                                }
                            }
                            RelayControl::RequestLog(log) => {
                                let _ = events.send(ClientEvent::Request(log)).await;
                            }
                            RelayControl::RequestLogs { logs } => {
                                for log in logs {
                                    let _ = events.send(ClientEvent::Request(log)).await;
                                }
                            }
                            RelayControl::Error { message, code, tunnel_id } => {
                                let _ = events
                                    .send(ClientEvent::RelayError { message, code, tunnel_id })
                                    .await;
                            }
                            RelayControl::Registered { .. } => {
                                tracing::debug!("relay re-sent Registered; ignoring");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Returns true when this notice should be shown (first time this code/message
/// is seen). Deduplication persists across reconnects, like the Node client.
fn first_notice(seen: &Arc<StdMutex<HashSet<String>>>, message: &str, code: Option<&str>) -> bool {
    let key = code
        .map(str::to_owned)
        .unwrap_or_else(|| message.to_owned());
    seen.lock().unwrap_or_else(|e| e.into_inner()).insert(key)
}

// ── Tunnel session (expose local services) ──────────────────────────────────

async fn run_tunnel_session<S>(
    parts: SessionParts,
    map: &Arc<HashMap<String, LocalTunnel>>,
    events: &mpsc::Sender<ClientEvent>,
    shutdown: &mut S,
) -> SessionEnd
where
    S: Future + Unpin,
{
    let SessionParts {
        mux,
        mut incoming,
        mut control,
        closer,
    } = parts;
    let down = Arc::new(StdMutex::new(HashSet::<String>::new()));

    let outcome = tokio::select! {
        _ = &mut *shutdown => SessionEnd::Shutdown,
        end = &mut control => end.unwrap_or_else(|e| {
            SessionEnd::Lost(format!("control task failed: {e}"))
        }),
        _ = accept_streams(&mut incoming, map.clone(), events.clone(), down) => {
            SessionEnd::Lost("relay closed the session".into())
        }
    };

    // Ask the driver to send a WebSocket Close, then let it drain.
    closer.close();
    if matches!(outcome, SessionEnd::Shutdown) {
        let _ = tokio::time::timeout(Duration::from_secs(1), mux.closed()).await;
    }
    control.abort();
    outcome
}

async fn accept_streams(
    incoming: &mut MuxIncoming,
    map: Arc<HashMap<String, LocalTunnel>>,
    events: mpsc::Sender<ClientEvent>,
    down: Arc<StdMutex<HashSet<String>>>,
) {
    while let Some(stream) = incoming.accept().await {
        tokio::spawn(handle_inbound_stream(
            stream,
            map.clone(),
            events.clone(),
            down.clone(),
        ));
    }
}

async fn handle_inbound_stream(
    mut stream: MuxStream,
    map: Arc<HashMap<String, LocalTunnel>>,
    events: mpsc::Sender<ClientEvent>,
    down: Arc<StdMutex<HashSet<String>>>,
) {
    let open: Option<StreamOpen> = match read_frame(&mut stream).await {
        Ok(open) => open,
        Err(e) => {
            tracing::debug!(error = %e, "inbound stream sent an invalid StreamOpen");
            return;
        }
    };

    match open {
        Some(StreamOpen::Http { tunnel, .. }) => {
            pipe_to_local(stream, tunnel, true, &map, &events, &down).await;
        }
        Some(StreamOpen::Tcp { tunnel, peer }) => {
            let _ = events
                .send(ClientEvent::TcpConnection {
                    tunnel: tunnel.clone(),
                    peer,
                })
                .await;
            pipe_to_local(stream, tunnel, false, &map, &events, &down).await;
        }
        Some(StreamOpen::Control) | Some(StreamOpen::Connect { .. }) | None => {
            let _ = stream.shutdown().await;
        }
    }
}

async fn pipe_to_local(
    mut stream: MuxStream,
    tunnel: String,
    http: bool,
    map: &Arc<HashMap<String, LocalTunnel>>,
    events: &mpsc::Sender<ClientEvent>,
    down: &Arc<StdMutex<HashSet<String>>>,
) {
    let Some(local) = map.get(&tunnel) else {
        tracing::warn!(tunnel = %tunnel, "relay opened a stream for an unknown tunnel id");
        if http {
            write_502(&mut stream, &format!("Unknown tunnel id: {tunnel}")).await;
        }
        let _ = stream.shutdown().await;
        return;
    };
    let target = local.target.clone();

    match TcpStream::connect(target.as_str()).await {
        Ok(mut socket) => {
            let _ = socket.set_nodelay(true);

            let was_down = down
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tunnel);
            if was_down {
                let _ = events
                    .send(ClientEvent::LocalRecovered {
                        tunnel: tunnel.clone(),
                        target: target.clone(),
                    })
                    .await;
            }

            if let Some(inspector) = &local.inspect {
                let tap = Arc::new(inspect::StreamInspector::new(
                    inspector.clone(),
                    tunnel.clone(),
                    target.clone(),
                ));
                let mut upstream = inspect::TeeIo::new(stream, tap.clone(), inspect::Tap::Request);
                let mut downstream = inspect::TeeIo::new(socket, tap, inspect::Tap::Response);
                let _ = copy_bidirectional_with_sizes(
                    &mut upstream,
                    &mut downstream,
                    COPY_BUF,
                    COPY_BUF,
                )
                .await;
                let _ = tokio::io::AsyncWriteExt::shutdown(&mut upstream).await;
            } else {
                let _ = copy_bidirectional_with_sizes(&mut stream, &mut socket, COPY_BUF, COPY_BUF)
                    .await;
                let _ = stream.shutdown().await;
            }
        }
        Err(e) => {
            let newly_down = down
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tunnel.clone());
            if newly_down {
                let _ = events
                    .send(ClientEvent::LocalUnreachable {
                        tunnel: tunnel.clone(),
                        target: target.clone(),
                        error: e.to_string(),
                    })
                    .await;
            }

            // The relay runs hyper over this stream, so answer with a valid
            // response the visitor can read instead of a bare close.
            if http {
                write_502(&mut stream, &format!("Failed to reach {target}: {e}")).await;
            }
            let _ = stream.shutdown().await;
        }
    }
}

async fn write_502(stream: &mut MuxStream, body: &str) {
    let response = format!(
        "HTTP/1.1 502 Bad Gateway\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len(),
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

// ── Connect session (reach a target from the relay) ─────────────────────────

async fn run_connect_session<S>(
    parts: SessionParts,
    listener: &TcpListener,
    target: &str,
    events: &mpsc::Sender<ClientEvent>,
    shutdown: &mut S,
) -> SessionEnd
where
    S: Future + Unpin,
{
    let SessionParts {
        mux,
        mut incoming,
        mut control,
        closer,
    } = parts;

    let outcome = tokio::select! {
        _ = &mut *shutdown => SessionEnd::Shutdown,
        end = &mut control => end.unwrap_or_else(|e| {
            SessionEnd::Lost(format!("control task failed: {e}"))
        }),
        _ = accept_forwarded(mux.clone(), listener, target, events.clone()) => {
            SessionEnd::Lost("local listener stopped".into())
        },
        _ = drain_incoming(&mut incoming) => {
            SessionEnd::Lost("relay closed the session".into())
        }
    };

    closer.close();
    if matches!(outcome, SessionEnd::Shutdown) {
        let _ = tokio::time::timeout(Duration::from_secs(1), mux.closed()).await;
    }
    control.abort();
    outcome
}

async fn drain_incoming(incoming: &mut MuxIncoming) {
    while let Some(mut stream) = incoming.accept().await {
        tokio::spawn(async move {
            let _ = stream.shutdown().await;
        });
    }
}

async fn accept_forwarded(
    mux: Mux,
    listener: &TcpListener,
    target: &str,
    events: mpsc::Sender<ClientEvent>,
) {
    loop {
        match listener.accept().await {
            Ok((socket, _peer)) => {
                let _ = events
                    .send(ClientEvent::ConnectOpen {
                        target: target.to_string(),
                    })
                    .await;
                tokio::spawn(forward_connection(
                    mux.clone(),
                    socket,
                    target.to_string(),
                    events.clone(),
                ));
            }
            Err(e) => {
                tracing::warn!(error = %e, "local accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn forward_connection(
    mux: Mux,
    mut socket: TcpStream,
    target: String,
    events: mpsc::Sender<ClientEvent>,
) {
    let mut stream = match mux.open().await {
        Ok(stream) => stream,
        Err(e) => {
            let _ = events
                .send(ClientEvent::ConnectFailed {
                    target,
                    error: format!("session is not available: {e}"),
                })
                .await;
            return;
        }
    };

    if let Err(e) = write_frame(
        &mut stream,
        &StreamOpen::Connect {
            target: target.clone(),
        },
    )
    .await
    {
        let _ = events
            .send(ClientEvent::ConnectFailed {
                target,
                error: format!("could not send the connect request: {e}"),
            })
            .await;
        return;
    }

    let reply = match read_frame::<_, ConnectReply>(&mut stream).await {
        Ok(Some(reply)) => reply,
        Ok(None) => {
            let _ = events
                .send(ClientEvent::ConnectFailed {
                    target,
                    error: "relay closed the connect stream".into(),
                })
                .await;
            return;
        }
        Err(e) => {
            let _ = events
                .send(ClientEvent::ConnectFailed {
                    target,
                    error: format!("invalid connect reply: {e}"),
                })
                .await;
            return;
        }
    };

    if !reply.ok {
        let _ = events
            .send(ClientEvent::ConnectFailed {
                target,
                error: reply
                    .error
                    .unwrap_or_else(|| "relay refused the connection".into()),
            })
            .await;
        let _ = stream.shutdown().await;
        return;
    }

    let _ = socket.set_nodelay(true);
    let _ = copy_bidirectional_with_sizes(&mut stream, &mut socket, COPY_BUF, COPY_BUF).await;
    let _ = stream.shutdown().await;
}

// ── URL / config helpers ────────────────────────────────────────────────────

/// Normalize a relay origin to a `ws(s)://…/_railgate/v3/connect` URL.
fn normalize_ws_url(input: &str) -> anyhow::Result<String> {
    let raw = input.trim();
    if raw.is_empty() {
        bail!("relay URL is empty");
    }

    let (scheme, rest) = match raw.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("ws".to_string(), raw),
    };
    let scheme = match scheme.as_str() {
        "ws" | "wss" => scheme,
        "http" => "ws".to_string(),
        "https" => "wss".to_string(),
        other => bail!("unsupported relay URL scheme {other:?}; use ws(s):// or http(s)://"),
    };

    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        bail!("relay URL {input:?} has no host");
    }
    if rest.ends_with(V3_CONNECT_PATH) {
        Ok(format!("{scheme}://{rest}"))
    } else {
        Ok(format!("{scheme}://{rest}{V3_CONNECT_PATH}"))
    }
}

fn validate_tunnels(tunnels: &[LocalTunnel]) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    for tunnel in tunnels {
        if tunnel.spec.id.trim().is_empty() {
            bail!("tunnel id must not be empty");
        }
        if tunnel.target.trim().is_empty() {
            bail!("tunnel {:?} has an empty local target", tunnel.spec.id);
        }
        if !seen.insert(tunnel.spec.id.as_str()) {
            bail!("duplicate tunnel id {:?}", tunnel.spec.id);
        }
    }
    if tunnels.is_empty() {
        tracing::debug!("registering a session with no tunnels");
    }
    Ok(())
}

// ── WebSocket close plumbing ────────────────────────────────────────────────

/// Lets a session owner ask the mux driver (which owns the socket) to send a
/// WebSocket Close and end. `Mux` has no close method, so the byte stream is
/// wrapped in [`CloseableIo`] before it is handed to the driver.
#[derive(Clone)]
struct WsCloser(Arc<ClosingState>);

impl WsCloser {
    fn close(&self) {
        self.0.closing.store(true, Ordering::Release);
        self.0.waker.wake();
    }
}

impl Drop for WsCloser {
    fn drop(&mut self) {
        // A handed-out closer going away means the session is done; leaving a
        // mux driver holding a live socket would be a leak.
        self.close();
    }
}

struct ClosingState {
    closing: AtomicBool,
    waker: AtomicWaker,
}

struct CloseableIo<S> {
    inner: S,
    state: Arc<ClosingState>,
}

impl<S> CloseableIo<S> {
    fn new(inner: S) -> (Self, WsCloser) {
        let state = Arc::new(ClosingState {
            closing: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        });
        (
            Self {
                inner,
                state: state.clone(),
            },
            WsCloser(state),
        )
    }
}

impl<S> CloseableIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Begin the WebSocket close handshake. Returns `true` once it completed.
    fn drive_close(&mut self, cx: &mut Context<'_>) -> bool {
        matches!(Pin::new(&mut self.inner).poll_shutdown(cx), Poll::Ready(_))
    }
}

impl<S> AsyncRead for CloseableIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.state.waker.register(cx.waker());
        if this.state.closing.load(Ordering::Acquire) {
            return if this.drive_close(cx) {
                Poll::Ready(Ok(())) // EOF: mux sees the session end
            } else {
                Poll::Pending
            };
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S> AsyncWrite for CloseableIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.state.waker.register(cx.waker());
        if this.state.closing.load(Ordering::Acquire) {
            return if this.drive_close(cx) {
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "websocket closing",
                )))
            } else {
                Poll::Pending
            };
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.state.waker.register(cx.waker());
        if this.state.closing.load(Ordering::Acquire) {
            return if this.drive_close(cx) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            };
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

// Compile-time reminder that the stream type stays concrete.
#[allow(dead_code)]
type ClientWs = WebSocketStream<MaybeTlsStream<TcpStream>>;
