//! The relay's HTTP/1.1 server: routing, dashboard, auth and upgrades.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HOST, REFERER, SEC_WEBSOCKET_ACCEPT,
    SEC_WEBSOCKET_KEY, SERVER, UPGRADE,
};
use http::{HeaderMap, Request, Response, StatusCode, Uri};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use railgate_proto::{
    WsByteStream, DASHBOARD_SUBDOMAIN, TUNNELS_API_PATH, V2_CONNECT_PATH, V3_CONNECT_PATH,
    WHOAMI_PATH,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;

use crate::access::{Principal, TokenSet};
use crate::body::{self, RespBody};
use crate::config::RelayConfig;
use crate::dashboard::{ActiveTunnelView, DashboardData, HistoricTunnelView, DASHBOARD_HTML};
use crate::forward::{self, text_response, ForwardRequest};
use crate::session;
use crate::state::{RelayState, SharedState};
use crate::store::StoreHandle;

/// Serve until the process ends (or the listener fails permanently).
pub async fn serve(listener: TcpListener, cfg: RelayConfig) -> anyhow::Result<()> {
    serve_with_shutdown(listener, cfg, std::future::pending::<()>()).await
}

/// Serve until `shutdown` resolves, then drain in-flight requests (up to 5s),
/// close sessions, and flush history — the equivalent of the Node relay's
/// `close()`.
pub async fn serve_with_shutdown<F>(
    listener: TcpListener,
    cfg: RelayConfig,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let acme_paths = crate::acme::ensure_certificate(&cfg).await?;
    let tls = match acme_paths {
        Some((cert, key)) => Some(crate::tls::TlsState::from_paths(cert, key)?),
        None => crate::tls::TlsState::from_config(&cfg)?,
    };
    let mut cfg = cfg;
    if let Some(tls) = &tls {
        cfg.protocol = "https".to_string();
        let base = cfg
            .base_domain
            .split(':')
            .next()
            .unwrap_or(&cfg.base_domain);
        cfg.wildcard_tls = tls.covers_wildcard(base);
    }
    let tokens = TokenSet::load(&cfg)?;
    let peers = crate::peers::PeerRegistry::from_config(&cfg).await?;
    let store = StoreHandle::open(cfg.db_path.as_deref());
    let redirect_port = cfg.http_redirect_port;
    let https_port = listener
        .local_addr()
        .map(|addr| addr.port())
        .unwrap_or(cfg.port);
    let state = Arc::new(RelayState::new(cfg, store, tokens, peers));

    tracing::info!(
        base_domain = %state.cfg.base_domain,
        protocol = %state.cfg.protocol,
        open_mode = state.is_open(),
        "railgate relay listening"
    );

    if let Some(tls) = &tls {
        tls.spawn_reload(state.shutdown.clone());
        #[cfg(unix)]
        {
            // Register the handler synchronously so a very early SIGHUP is
            // never delivered to the default (terminating) disposition.
            if let Ok(mut sighup) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            {
                let tls = tls.clone();
                let token = state.shutdown.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = token.cancelled() => return,
                            signal = sighup.recv() => {
                                if signal.is_none() { return; }
                                match tls.reload() {
                                    Ok(()) => tracing::info!("TLS certificate reloaded on SIGHUP"),
                                    Err(err) => tracing::warn!(error = %err, "SIGHUP TLS reload failed"),
                                }
                            }
                        }
                    }
                });
            }
        }
        if state.cfg.acme.is_some() {
            crate::acme::spawn_renewal(state.cfg.clone(), tls.clone(), state.shutdown.clone());
        }
    }
    if let (Some(port), Some(_)) = (redirect_port, tls.as_ref()) {
        match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(redirect_listener) => {
                let token = state.shutdown.clone();
                tokio::spawn(async move {
                    crate::tls::serve_redirect(redirect_listener, https_port, token).await;
                });
            }
            Err(err) => tracing::warn!(port, error = %err, "HTTP redirect listener failed"),
        }
    }

    let mut shutdown = std::pin::pin!(shutdown);
    let mut connections = JoinSet::new();

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = state.shutdown.cancelled() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        // Tunnel sessions carry many small yamux frames; Nagle
                        // plus the peer's delayed ACK adds ~40 ms per exchange.
                        let _ = stream.set_nodelay(true);
                        let state = state.clone();
                        let tls = tls.clone();
                        connections.spawn(async move {
                            let io = if let Some(tls) = tls {
                                match tls.acceptor().accept(stream).await {
                                    Ok(stream) => ConnIo::Tls(Box::new(stream)),
                                    Err(err) => {
                                        tracing::debug!(error = %err, "TLS handshake failed");
                                        return;
                                    }
                                }
                            } else {
                                ConnIo::Plain(stream)
                            };
                            serve_connection(state, io, peer).await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    // Stop accepting and refuse new forwarded requests while draining.
    state.shutting_down.store(true, Ordering::SeqCst);
    drop(listener);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while state.inflight.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    state.close_all_sessions("relay shutting down");

    let grace = tokio::time::Instant::now() + Duration::from_millis(500);
    while !connections.is_empty() && tokio::time::Instant::now() < grace {
        tokio::select! {
            _ = connections.join_next() => {}
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}

    state.store.dispose().await;
    state.shutdown.cancel();
    tracing::info!("railgate relay stopped");
    Ok(())
}

/// A handle to a relay running on a spawned task.
pub struct RelayHandle {
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl RelayHandle {
    /// Start a relay on `listener` in a new task.
    pub fn spawn(listener: TcpListener, cfg: RelayConfig) -> Self {
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        let task = tokio::spawn(async move {
            serve_with_shutdown(listener, cfg, token.cancelled_owned()).await
        });
        Self { shutdown, task }
    }

    /// Cloneable token; cancelling it starts the graceful shutdown.
    pub fn token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Gracefully drain and wait for the server task.
    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.shutdown.cancel();
        join(self.task).await
    }

    /// Wait for the server to stop on its own.
    pub async fn wait(self) -> anyhow::Result<()> {
        join(self.task).await
    }
}

async fn join(task: tokio::task::JoinHandle<anyhow::Result<()>>) -> anyhow::Result<()> {
    match task.await {
        Ok(result) => result,
        Err(err) => Err(anyhow::anyhow!("relay task failed: {err}")),
    }
}

async fn serve_connection(state: SharedState, stream: ConnIo, peer: SocketAddr) {
    let service = service_fn(move |req: Request<Incoming>| {
        let state = state.clone();
        async move { Ok::<_, Infallible>(route(state, req, peer).await) }
    });
    let connection = hyper::server::conn::http1::Builder::new()
        .max_buf_size(crate::HTTP_MAX_BUF_SIZE)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    if let Err(err) = connection.await {
        tracing::debug!(error = %err, "visitor connection ended");
    }
}

async fn route(
    state: SharedState,
    mut req: Request<Incoming>,
    peer: SocketAddr,
) -> Response<RespBody> {
    let path = req.uri().path().to_string();
    let host = req
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let is_upgrade = req.headers().contains_key(UPGRADE);
    let on_upgrade = if is_upgrade {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };
    let (parts, body) = req.into_parts();

    // Peer-to-peer endpoints authenticate with RAILGATE_PEER_SECRET. They are
    // matched before tunnel routing so a peer URL that happens to look like a
    // tunnel subdomain still reaches them.
    if path.starts_with("/_railgate/internal/") {
        return crate::peers::handle_internal(&state, &parts.method, &path, &parts.headers).await;
    }

    // Prometheus text exposition.
    if path == crate::metrics::METRICS_PATH {
        if !state.cfg.metrics_public && authenticate(&state, &parts.headers).is_none() {
            return text_response(StatusCode::UNAUTHORIZED, "Unauthorized\n");
        }
        let body = crate::metrics::render(&state);
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
            .header(SERVER, crate::SERVER_HEADER)
            .body(body::full(Bytes::from(body)))
            .expect("metrics response");
    }

    // 1. Relay identity.
    if path == WHOAMI_PATH {
        if authenticate(&state, &parts.headers).is_none() {
            return json_response(
                StatusCode::UNAUTHORIZED,
                serde_json::json!({ "ok": false, "error": "Invalid token" }),
            );
        }
        return json_response(
            StatusCode::OK,
            serde_json::json!({
                "ok": true,
                "baseDomain": state.cfg.base_domain,
                "protocol": state.cfg.protocol,
                "protocolVersion": 2,
                "protocolVersions": [2, 3],
                "openMode": state.is_open(),
                "version": env!("CARGO_PKG_VERSION"),
            }),
        );
    }

    // 2. Tunnel control WebSocket.
    if path == V3_CONNECT_PATH {
        let Some(principal) = authenticate(&state, &parts.headers) else {
            return json_response(
                StatusCode::UNAUTHORIZED,
                serde_json::json!({ "ok": false, "error": "Invalid token" }),
            );
        };
        return accept_v3(state, principal, parts.headers, on_upgrade, peer).await;
    }
    if path == V2_CONNECT_PATH {
        let Some(principal) = authenticate(&state, &parts.headers) else {
            return json_response(
                StatusCode::UNAUTHORIZED,
                serde_json::json!({ "ok": false, "error": "Invalid token" }),
            );
        };
        return crate::v2::accept(state, principal, parts.headers, on_upgrade, peer).await;
    }

    // 3. Subdomain, then path mode.
    let query = parts
        .uri
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let wants_cluster = parts
        .uri
        .query()
        .map(|query| {
            query
                .split('&')
                .any(|part| part == "cluster=1" || part == "cluster=true" || part == "cluster")
        })
        .unwrap_or(false);
    let original_uri = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    let mut target: Option<(String, String, Option<String>)> = None;
    if let Some(name) = extract_subdomain(&host, &state.cfg.base_domain) {
        target = Some((name, format!("{path}{query}"), None));
    } else if let Some((name, tail)) = match_path_mode(&path) {
        target = Some((
            name.clone(),
            format!("{tail}{query}"),
            Some(format!("/_t/{name}")),
        ));
    }

    if let Some((name, forward_path, path_prefix)) = target {
        // The reserved dashboard subdomain always serves the dashboard.
        if name == DASHBOARD_SUBDOMAIN {
            if path == TUNNELS_API_PATH {
                return tunnels_api(&state, wants_cluster).await;
            }
            return dashboard_page();
        }

        let local = state.tunnel(&name).filter(|tunnel| tunnel.is_live());
        if let Some(tunnel) = local {
            if state.shutting_down.load(Ordering::SeqCst) {
                return text_response(StatusCode::SERVICE_UNAVAILABLE, "Relay shutting down\n");
            }
            let forwarded = ForwardRequest {
                method: parts.method,
                path: forward_path,
                headers: parts.headers,
                body,
                on_upgrade,
                peer: Some(peer),
                path_prefix,
                version: parts.version,
            };
            if tunnel.v2.is_some() {
                return crate::v2::forward(state, tunnel, forwarded).await;
            }
            return forward::forward(state, tunnel, forwarded).await;
        }

        // No local tunnel: consult peers, then proxy to the owner.
        if let Some(stale) = state.tunnel(&name) {
            state.retire_tunnel(&stale, "disconnected");
        }
        if state.shutting_down.load(Ordering::SeqCst) {
            return text_response(StatusCode::SERVICE_UNAVAILABLE, "Relay shutting down\n");
        }
        if parts.headers.contains_key(crate::peers::HOP_HEADER) {
            return text_response(
                StatusCode::BAD_GATEWAY,
                "Tunnel not found on this replica\n",
            );
        }
        let owner = match &state.peers {
            Some(peers) => peers.owner(&name, true).await,
            None => None,
        };
        let Some(owner) = owner else {
            return text_response(
                StatusCode::BAD_GATEWAY,
                &format!("No tunnel found for subdomain: {name}\n"),
            );
        };
        let forwarded = crate::peers::PeerForward {
            method: parts.method,
            uri: original_uri,
            headers: parts.headers,
            body,
            on_upgrade,
        };
        return crate::peers::proxy(state, &owner, forwarded).await;
    }

    // 4. Base host.
    if path == "/" {
        return dashboard_page();
    }
    if path == TUNNELS_API_PATH {
        return tunnels_api(&state, wants_cluster).await;
    }
    notify_prefix_escape(&state, &parts.headers, &format!("{path}{query}"));
    text_response(StatusCode::OK, "railgate relay server\n")
}

async fn accept_v3(
    state: SharedState,
    principal: std::sync::Arc<Principal>,
    headers: HeaderMap,
    on_upgrade: Option<hyper::upgrade::OnUpgrade>,
    peer: SocketAddr,
) -> Response<RespBody> {
    let Some(key) = headers
        .get(SEC_WEBSOCKET_KEY)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
    else {
        return text_response(StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key\n");
    };
    let Some(upgrade) = on_upgrade else {
        return text_response(
            StatusCode::UPGRADE_REQUIRED,
            "Expected a WebSocket upgrade\n",
        );
    };
    let accept = derive_accept_key(key.as_bytes());
    let client_ip = effective_client_ip(&state, &headers, peer);

    tokio::spawn(async move {
        match upgrade.await {
            Ok(upgraded) => {
                let stream = WebSocketStream::from_raw_socket(
                    TokioIo::new(upgraded),
                    Role::Server,
                    Some(railgate_proto::tunnel_ws_config()),
                )
                .await;
                session::run_session(state, principal, WsByteStream::new(stream), Some(client_ip))
                    .await;
            }
            Err(err) => {
                tracing::debug!(error = %err, "v3 websocket upgrade failed");
            }
        }
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(CONNECTION, "upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_ACCEPT, accept)
        .header(SERVER, crate::SERVER_HEADER)
        .body(body::empty())
        .expect("101 response")
}

fn dashboard_page() -> Response<RespBody> {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .header(SERVER, crate::SERVER_HEADER)
        .body(body::full(DASHBOARD_HTML))
        .expect("dashboard response")
}

async fn tunnels_api(state: &SharedState, cluster: bool) -> Response<RespBody> {
    let data = if cluster {
        crate::peers::cluster_data(state).await
    } else {
        dashboard_data(state, None).await
    };
    dashboard_json(data)
}

pub(crate) async fn dashboard_data(state: &SharedState, replica: Option<String>) -> DashboardData {
    let history = state.store.recent_closed(100).await;

    let mut active: Vec<ActiveTunnelView> = {
        let map = state.tunnels.read().unwrap();
        map.values()
            .map(|tunnel| ActiveTunnelView {
                subdomain: tunnel.name.clone(),
                kind: tunnel.kind.kind_str().to_string(),
                url: format!(
                    "{}://{}.{}",
                    state.cfg.protocol, tunnel.name, state.cfg.base_domain
                ),
                tcp_addr: tunnel.tcp_addr.clone(),
                token: tunnel.token_name.clone(),
                replica: replica.clone(),
                client_ip: tunnel.client_ip.clone(),
                opened_at: tunnel.created_at,
                request_count: tunnel.request_count.load(Ordering::Relaxed),
                ws_connections: tunnel.ws_connections.load(Ordering::Relaxed),
                pending_requests: tunnel.pending_requests.load(Ordering::Relaxed),
            })
            .collect()
    };
    active.sort_by(|a, b| a.subdomain.cmp(&b.subdomain));

    DashboardData {
        base_domain: state.cfg.base_domain.clone(),
        protocol: state.cfg.protocol.clone(),
        open_mode: state.is_open(),
        durable_history: state.store.durable(),
        active,
        history: history
            .into_iter()
            .map(|record| HistoricTunnelView {
                subdomain: record.subdomain,
                client_ip: record.client_ip,
                opened_at: record.opened_at,
                closed_at: record.closed_at,
                request_count: record.request_count,
                close_reason: record.close_reason,
            })
            .collect(),
    }
}

pub(crate) fn dashboard_json(data: DashboardData) -> Response<RespBody> {
    let bytes = serde_json::to_vec(&data).unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store")
        .header(SERVER, crate::SERVER_HEADER)
        .body(body::full(Bytes::from(bytes)))
        .expect("api response")
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response<RespBody> {
    let bytes = serde_json::to_vec(&value).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(SERVER, crate::SERVER_HEADER)
        .body(body::full(Bytes::from(bytes)))
        .expect("json response")
}

fn authenticate(state: &RelayState, headers: &HeaderMap) -> Option<std::sync::Arc<Principal>> {
    let principal = state.tokens.authenticate(headers);
    if principal.is_none() {
        state
            .metrics
            .auth_failure(crate::metrics::AuthFailure::Token);
    }
    principal
}

/// Visitor address for logs/dashboard. Behind a trusted proxy (Railway), the
/// first `X-Forwarded-For` hop is the real client.
pub(crate) fn effective_client_ip(
    state: &RelayState,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> String {
    if state.cfg.trusted_proxy {
        if let Some(first) = headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|xff| xff.split(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return first.to_string();
        }
    }
    peer.ip().to_string()
}

fn extract_subdomain(host: &str, base_domain: &str) -> Option<String> {
    let hostname = host.split(':').next().unwrap_or("");
    let base = base_domain.split(':').next().unwrap_or("");
    if base.is_empty() {
        return None;
    }
    let suffix = format!(".{base}");
    let prefix = hostname.strip_suffix(&suffix)?;
    if prefix.is_empty() || prefix.contains('.') {
        return None;
    }
    Some(prefix.to_string())
}

/// `/_t/<name>(/...)?` → (`name`, forwarded tail).
fn match_path_mode(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/_t/")?;
    let mut parts = rest.splitn(2, '/');
    let name = parts.next().unwrap_or("");
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    let tail = match parts.next() {
        Some(rest) => format!("/{rest}"),
        None => "/".to_string(),
    };
    Some((name.to_string(), tail))
}

/// Warn a tunnel once per session when a request escaped its path prefix,
/// matching `notifyPrefixEscape` in `relay/src/server.ts`.
fn notify_prefix_escape(state: &RelayState, headers: &HeaderMap, request_path: &str) {
    let Some(referer) = headers.get(REFERER).and_then(|value| value.to_str().ok()) else {
        return;
    };
    let Ok(uri) = referer.parse::<Uri>() else {
        return;
    };
    let Some((name, _)) = match_path_mode(uri.path()) else {
        return;
    };
    let Some(tunnel) = state.tunnel(&name) else {
        return;
    };
    if tunnel.warned_path_leak.swap(true, Ordering::SeqCst) {
        return;
    }
    let message = format!(
        "A request to \"{request_path}\" escaped the tunnel path prefix (likely a URL built in JavaScript, e.g. fetch() or WebSocket). Apps that construct absolute URLs in JS need a dedicated subdomain — run `railgate domain add`."
    );
    let _ = tunnel
        .control_tx
        .try_send(railgate_proto::RelayControl::Notice {
            message,
            code: Some("path-escape".to_string()),
        });
}

/// Plain or TLS visitor connection. TLS is per-connection; the listener is
/// shared.
enum ConnIo {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl Unpin for ConnIo {}

impl AsyncRead for ConnIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ConnIo::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            ConnIo::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ConnIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ConnIo::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            ConnIo::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ConnIo::Plain(stream) => Pin::new(stream).poll_flush(cx),
            ConnIo::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ConnIo::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            ConnIo::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}
