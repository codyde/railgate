//! Shared fixtures for the relay integration tests: an in-process relay, a
//! minimal v3 tunnel client built directly on `railgate-proto`, and a local
//! echo/streaming upstream.

#![allow(dead_code)]

use std::convert::Infallible;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_TYPE, HOST, LOCATION, SEC_WEBSOCKET_ACCEPT,
    SEC_WEBSOCKET_KEY, SET_COOKIE, UPGRADE,
};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use railgate_proto::{
    read_frame, write_frame, ClientControl, Mux, MuxConfig, MuxIncoming, RegisteredTunnel,
    RelayControl, Side, StreamOpen, TunnelKind, TunnelSpec, WsByteStream, PROTOCOL_VERSION,
    V3_CONNECT_PATH,
};
use railgate_relay::{serve_with_shutdown, RelayConfig};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use tokio_tungstenite::{connect_async, WebSocketStream};
use tokio_util::sync::CancellationToken;

pub type TestBody = BoxBody<Bytes, io::Error>;

pub fn full(bytes: impl Into<Bytes>) -> TestBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

pub fn empty() -> TestBody {
    full(Bytes::new())
}

pub struct TestRelay {
    pub port: u16,
    pub base_domain: String,
    pub token: Option<String>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl TestRelay {
    pub async fn start(token: Option<&str>) -> Self {
        Self::start_cfg(0, token, |_| {}).await
    }

    pub async fn start_with(
        token: Option<&str>,
        max_body_bytes: u64,
        request_timeout: Duration,
    ) -> Self {
        Self::start_cfg(0, token, move |cfg| {
            cfg.max_body_bytes = max_body_bytes;
            cfg.request_timeout = request_timeout;
        })
        .await
    }

    /// Start on a specific port (`0` = ephemeral). Used to restart a relay on
    /// the same address.
    pub async fn start_on(port: u16, token: Option<&str>) -> Self {
        Self::start_cfg(port, token, |_| {}).await
    }

    pub async fn start_cfg(
        port: u16,
        token: Option<&str>,
        configure: impl FnOnce(&mut RelayConfig),
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        Self::start_bound(listener, token, configure).await
    }

    /// Start on an already-bound listener (needed when peers must be told each
    /// other's final ports before any relay starts accepting).
    pub async fn start_bound(
        listener: TcpListener,
        token: Option<&str>,
        configure: impl FnOnce(&mut RelayConfig),
    ) -> Self {
        let port = listener.local_addr().unwrap().port();
        let mut cfg = RelayConfig {
            base_domain: format!("localhost:{port}"),
            token: token.map(str::to_string),
            protocol: "http".to_string(),
            db_path: Some(std::path::PathBuf::from(":memory:")),
            trusted_proxy: false,
            wildcard_tls: false,
            request_timeout: Duration::from_secs(5),
            max_body_bytes: 100 * 1024 * 1024,
            ..Default::default()
        };
        configure(&mut cfg);
        let base_domain = cfg.base_domain.clone();
        let shutdown = CancellationToken::new();
        let shutdown_future = shutdown.clone();
        let task = tokio::spawn(async move {
            serve_with_shutdown(listener, cfg, shutdown_future.cancelled_owned()).await
        });
        Self {
            port,
            base_domain,
            token: token.map(str::to_string),
            shutdown,
            task,
        }
    }

    pub fn host(&self, name: &str) -> String {
        format!("{}.{}", name, self.base_domain)
    }

    pub async fn stop(self) {
        self.shutdown.cancel();
        let _ = timeout(Duration::from_secs(10), self.task).await;
    }
}

pub fn http_spec(id: &str, name: Option<&str>) -> TunnelSpec {
    TunnelSpec {
        id: id.to_string(),
        kind: TunnelKind::Http {
            host_header: None,
            basic_auth: None,
            allow_ips: Vec::new(),
        },
        name: name.map(str::to_string),
        force: false,
    }
}

pub fn tcp_spec(id: &str, name: Option<&str>, remote_port: Option<u16>) -> TunnelSpec {
    TunnelSpec {
        id: id.to_string(),
        kind: TunnelKind::Tcp {
            remote_port,
            allow_ips: Vec::new(),
        },
        name: name.map(str::to_string),
        force: false,
    }
}

pub fn http_spec_access(
    id: &str,
    name: Option<&str>,
    basic_auth: Option<&str>,
    allow_ips: &[&str],
) -> TunnelSpec {
    let mut spec = http_spec(id, name);
    spec.kind = TunnelKind::Http {
        host_header: None,
        basic_auth: basic_auth.map(str::to_string),
        allow_ips: allow_ips.iter().map(|s| s.to_string()).collect(),
    };
    spec
}

pub fn tcp_spec_access(
    id: &str,
    name: Option<&str>,
    remote_port: Option<u16>,
    allow_ips: &[&str],
) -> TunnelSpec {
    let mut spec = tcp_spec(id, name, remote_port);
    spec.kind = TunnelKind::Tcp {
        remote_port,
        allow_ips: allow_ips.iter().map(|s| s.to_string()).collect(),
    };
    spec
}

pub struct TestTunnel {
    pub registered: Vec<RegisteredTunnel>,
    pub events: mpsc::UnboundedReceiver<RelayControl>,
    pub streams_opened: Arc<AtomicUsize>,
    pub marker: String,
}

/// Connect a v3 test client and register `specs`. Returns the relay's first
/// `Registered` outcome, or the first `Error` as a string.
pub async fn try_connect(
    relay: &TestRelay,
    specs: Vec<TunnelSpec>,
    marker: &str,
) -> Result<TestTunnel, String> {
    try_connect_with_token(relay, relay.token.as_deref(), specs, marker).await
}

pub async fn try_connect_with_token(
    relay: &TestRelay,
    token: Option<&str>,
    specs: Vec<TunnelSpec>,
    marker: &str,
) -> Result<TestTunnel, String> {
    let url = format!("ws://127.0.0.1:{}{}", relay.port, V3_CONNECT_PATH);
    let mut request: Request<()> = url.as_str().into_client_request().unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    }
    let (ws, _) = connect_async(request)
        .await
        .map_err(|err| format!("websocket connect failed: {err:?}"))?;

    let (mux, incoming) = Mux::spawn(WsByteStream::new(ws), Side::Client, MuxConfig::default());

    let mut control = mux
        .open()
        .await
        .map_err(|err| format!("open control stream: {err:?}"))?;
    write_frame(&mut control, &StreamOpen::Control)
        .await
        .map_err(|err| format!("write control open: {err:?}"))?;
    let (mut read_half, mut write_half) = tokio::io::split(control);

    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ClientControl>();
    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<RelayControl>();

    tokio::spawn(async move {
        while let Some(message) = ctl_rx.recv().await {
            if write_frame(&mut write_half, &message).await.is_err() {
                break;
            }
        }
    });

    let pong_tx = ctl_tx.clone();
    let events = evt_tx.clone();
    tokio::spawn(async move {
        while let Ok(Some(message)) = read_frame::<_, RelayControl>(&mut read_half).await {
            if let RelayControl::Ping { nonce } = &message {
                let _ = pong_tx.send(ClientControl::Pong { nonce: *nonce });
            }
            if events.send(message).is_err() {
                break;
            }
        }
    });

    ctl_tx
        .send(ClientControl::Register {
            protocol_version: PROTOCOL_VERSION,
            client_version: "railgate-test-client".to_string(),
            tunnels: specs,
        })
        .map_err(|err| format!("send register: {err}"))?;

    let first = timeout(Duration::from_secs(5), evt_rx.recv())
        .await
        .map_err(|_| "timed out waiting for register reply".to_string())?
        .ok_or_else(|| "control stream closed before register reply".to_string())?;

    let registered = match first {
        RelayControl::Registered { tunnels, .. } => tunnels,
        RelayControl::Error { message, .. } => return Err(message),
        other => return Err(format!("unexpected reply: {other:?}")),
    };

    let streams_opened = Arc::new(AtomicUsize::new(0));
    let counter = streams_opened.clone();
    spawn_upstream(incoming, counter, marker.to_string());
    Ok(TestTunnel {
        registered,
        events: evt_rx,
        streams_opened,
        marker: marker.to_string(),
    })
}

/// Serve the hyper test upstream on every incoming tunnel stream.
pub fn spawn_upstream(mut incoming: MuxIncoming, counter: Arc<AtomicUsize>, marker: String) {
    tokio::spawn(async move {
        while let Some(mut stream) = incoming.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let marker = marker.clone();
            tokio::spawn(async move {
                // Consume the StreamOpen preamble; everything after is HTTP/1.1.
                let _ = read_frame::<_, StreamOpen>(&mut stream).await;
                let service = service_fn(move |req| {
                    let marker = marker.clone();
                    async move { upstream(req, marker).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
}

/// Like [`connect_tunnel`], but every stream gets `response` as raw bytes.
/// Used to exercise response parsing and malformed-upstream handling.
pub async fn connect_tunnel_raw(
    relay: &TestRelay,
    specs: Vec<TunnelSpec>,
    response: &'static [u8],
) -> TestTunnel {
    try_connect_raw(relay, relay.token.as_deref(), specs, response)
        .await
        .unwrap_or_else(|err| panic!("tunnel registration failed: {err}"))
}

pub async fn try_connect_raw(
    relay: &TestRelay,
    token: Option<&str>,
    specs: Vec<TunnelSpec>,
    response: &'static [u8],
) -> Result<TestTunnel, String> {
    let url = format!("ws://127.0.0.1:{}{}", relay.port, V3_CONNECT_PATH);
    let mut request: Request<()> = url.as_str().into_client_request().unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    }
    let (ws, _) = connect_async(request)
        .await
        .map_err(|err| format!("websocket connect failed: {err:?}"))?;
    let (mux, mut incoming) = Mux::spawn(WsByteStream::new(ws), Side::Client, MuxConfig::default());
    let mut control = mux
        .open()
        .await
        .map_err(|err| format!("open control stream: {err:?}"))?;
    write_frame(&mut control, &StreamOpen::Control)
        .await
        .map_err(|err| format!("write control open: {err:?}"))?;
    let (mut read_half, mut write_half) = tokio::io::split(control);
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ClientControl>();
    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<RelayControl>();
    tokio::spawn(async move {
        while let Some(message) = ctl_rx.recv().await {
            if write_frame(&mut write_half, &message).await.is_err() {
                break;
            }
        }
    });
    let pong_tx = ctl_tx.clone();
    let events = evt_tx.clone();
    tokio::spawn(async move {
        while let Ok(Some(message)) = read_frame::<_, RelayControl>(&mut read_half).await {
            if let RelayControl::Ping { nonce } = &message {
                let _ = pong_tx.send(ClientControl::Pong { nonce: *nonce });
            }
            if events.send(message).is_err() {
                break;
            }
        }
    });
    ctl_tx
        .send(ClientControl::Register {
            protocol_version: PROTOCOL_VERSION,
            client_version: "railgate-test-client".to_string(),
            tunnels: specs,
        })
        .map_err(|err| format!("send register: {err}"))?;
    let first = timeout(Duration::from_secs(5), evt_rx.recv())
        .await
        .map_err(|_| "timed out waiting for register reply".to_string())?
        .ok_or_else(|| "control stream closed before register reply".to_string())?;
    let registered = match first {
        RelayControl::Registered { tunnels, .. } => tunnels,
        RelayControl::Error { message, .. } => return Err(message),
        other => return Err(format!("unexpected reply: {other:?}")),
    };
    let streams_opened = Arc::new(AtomicUsize::new(0));
    let counter = streams_opened.clone();
    tokio::spawn(async move {
        while let Some(mut stream) = incoming.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let _ = read_frame::<_, StreamOpen>(&mut stream).await;
                let _ = stream.write_all(response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Ok(TestTunnel {
        registered,
        events: evt_rx,
        streams_opened,
        marker: "raw".to_string(),
    })
}

pub async fn connect_tunnel(relay: &TestRelay, specs: Vec<TunnelSpec>, marker: &str) -> TestTunnel {
    try_connect(relay, specs, marker)
        .await
        .unwrap_or_else(|err| panic!("tunnel registration failed: {err}"))
}

pub async fn connect_tunnel_with_token(
    relay: &TestRelay,
    token: Option<&str>,
    specs: Vec<TunnelSpec>,
    marker: &str,
) -> TestTunnel {
    try_connect_with_token(relay, token, specs, marker)
        .await
        .unwrap_or_else(|err| panic!("tunnel registration failed: {err}"))
}

// ── Upstream service used by the tunnel client ──

async fn upstream(
    req: Request<Incoming>,
    marker: String,
) -> Result<Response<TestBody>, Infallible> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let mut response = if path.ends_with("/ws") && req.headers().contains_key(UPGRADE) {
        return Ok(websocket_upgrade(req, marker));
    } else if path.ends_with("/echo") {
        let body = req.into_body().collect().await.unwrap().to_bytes();
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(full(body))
            .unwrap()
    } else if path.ends_with("/headers") {
        let mut map = serde_json::Map::new();
        for (name, value) in req.headers() {
            map.insert(
                name.to_string(),
                serde_json::Value::String(String::from_utf8_lossy(value.as_bytes()).to_string()),
            );
        }
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/json")
            .body(full(serde_json::to_vec(&map).unwrap()))
            .unwrap()
    } else if path.ends_with("/redirect") {
        Response::builder()
            .status(StatusCode::FOUND)
            .header(LOCATION, "/login")
            .header(SET_COOKIE, "sid=1; Path=/; HttpOnly")
            .body(empty())
            .unwrap()
    } else if path.ends_with("/html") {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/html; charset=utf-8")
            .body(full("<html><head><link href=\"/style.css\"></head></html>"))
            .unwrap()
    } else if path.ends_with("/slow") {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(SlowBody::new(50 * 1024 * 1024).boxed())
            .unwrap()
    } else if path.ends_with("/hang") {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/plain")
            .body(full("too late"))
            .unwrap()
    } else if path.ends_with("/no-content") {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(empty())
            .unwrap()
    } else if path.ends_with("/not-modified") {
        Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header("etag", "\"v1\"")
            .body(empty())
            .unwrap()
    } else if path.ends_with("/chunked") {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(SlowBody::new(100 * 1024).boxed())
            .unwrap()
    } else if path.ends_with("/big") {
        let body = vec![b'z'; 50 * 1024 * 1024];
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(full(body))
            .unwrap()
    } else if path.ends_with("/hello") {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/plain")
            .body(full("hello"))
            .unwrap()
    } else {
        let body = format!("hello world ({method})");
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/plain")
            .body(full(body))
            .unwrap()
    };
    response
        .headers_mut()
        .insert("x-upstream", marker.parse().unwrap());
    Ok(response)
}

fn websocket_upgrade(mut req: Request<Incoming>, marker: String) -> Response<TestBody> {
    let key = req
        .headers()
        .get(SEC_WEBSOCKET_KEY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let accept = derive_accept_key(key.as_bytes());
    let on_upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        if let Ok(upgraded) = on_upgrade.await {
            let ws =
                WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
            let (mut sink, mut stream) = ws.split();
            while let Some(Ok(message)) = stream.next().await {
                match message {
                    Message::Text(text) => {
                        if sink.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                    Message::Binary(data) => {
                        if sink.send(Message::Binary(data)).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(CONNECTION, "upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_ACCEPT, accept)
        .header("x-upstream", marker)
        .body(empty())
        .unwrap()
}

struct SlowBody {
    remaining: usize,
}

impl SlowBody {
    fn new(total: usize) -> Self {
        Self { remaining: total }
    }
}

impl Body for SlowBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        let n = self.remaining.min(64 * 1024);
        self.remaining -= n;
        Poll::Ready(Some(Ok(Frame::data(Bytes::from(vec![b'x'; n])))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining as u64)
    }
}

// ── Visitor helpers ──

pub async fn http_request(
    port: u16,
    host: &str,
    method: Method,
    path: &str,
    body: Option<Bytes>,
) -> (StatusCode, HeaderMap, Bytes) {
    http_request_with_headers(port, host, method, path, body, &[]).await
}

pub async fn http_request_with_headers(
    port: u16,
    host: &str,
    method: Method,
    path: &str,
    body: Option<Bytes>,
    extra: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, host);
    for (name, value) in extra {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Full::new(body.unwrap_or_default())).unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, bytes)
}

pub async fn ws_connect(
    port: u16,
    host: &str,
    path: &str,
) -> WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let url = format!("ws://127.0.0.1:{port}{path}");
    let mut request: Request<()> = url.as_str().into_client_request().unwrap();
    request.headers_mut().insert(HOST, host.parse().unwrap());
    let (ws, _) = connect_async(request).await.unwrap();
    ws
}

/// Raw connection attempt used to assert 401 responses.
pub async fn ws_connect_status(
    port: u16,
    token: Option<&str>,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    let url = format!("ws://127.0.0.1:{port}{V3_CONNECT_PATH}");
    let mut request: Request<()> = url.as_str().into_client_request().unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    }
    connect_async(request).await.map(|_| ())
}
