//! Protocol-v2 compatibility tests.
//!
//! Two layers:
//! * A real Node v0.6 CLI (`bench/cli/dist/index.js`) driving the Rust relay,
//!   which is the compatibility contract that matters in production. Skipped
//!   with a printed message when `node` or that bundle is unavailable.
//! * A minimal Rust v2 client, ported from `relay/src/server.test.ts`, covering
//!   the message-level behaviour (including flow-pause/resume and cross-
//!   namespace eviction with v3 tunnels).

mod support;

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_TYPE, HOST, LOCATION, SEC_WEBSOCKET_ACCEPT,
    SEC_WEBSOCKET_KEY, SET_COOKIE, UPGRADE,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use railgate_proto::{RelayControl, TUNNELS_API_PATH, V2_CONNECT_PATH};
use serde_json::{json, Value};
use support::*;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use tokio_tungstenite::{connect_async, WebSocketStream};
use tokio_util::sync::CancellationToken;

type TestBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

fn body(bytes: impl Into<Bytes>) -> TestBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

fn empty() -> TestBody {
    body(Bytes::new())
}

// ═══════════════════════════════════════════════════════════════════════
// Real Node CLI
// ═══════════════════════════════════════════════════════════════════════

const CLI_PATH: &str = "/home/codyde/railgate-worktrees/bench/cli/dist/index.js";
const TOKEN: &str = "v2-compat-token";

fn real_cli() -> Option<PathBuf> {
    let path = PathBuf::from(CLI_PATH);
    if !path.is_file() {
        eprintln!("skipping real Node CLI test: {CLI_PATH} is missing");
        return None;
    }
    match Command::new("node").arg("--version").output() {
        Ok(output) if output.status.success() => Some(path),
        _ => {
            eprintln!("skipping real Node CLI test: `node` is not available");
            None
        }
    }
}

struct CliProcess {
    child: Option<Child>,
}

impl CliProcess {
    fn spawn(
        cli: &Path,
        relay_port: u16,
        upstream_port: u16,
        token: &str,
        subdomain: &str,
        force: bool,
    ) -> Self {
        let mut command = Command::new("node");
        command
            .arg(cli)
            .arg("http")
            .arg(upstream_port.to_string())
            .arg("--relay")
            .arg(format!("ws://127.0.0.1:{relay_port}"))
            .arg("--token")
            .arg(token)
            .arg("--subdomain")
            .arg(subdomain)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if force {
            command.arg("--force");
        }
        let child = command.spawn().expect("spawn node CLI");
        Self { child: Some(child) }
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for CliProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

struct Upstream {
    port: u16,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl Upstream {
    async fn start(marker: &'static str) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let marker = marker.to_string();
                        tokio::spawn(async move {
                            let service = service_fn(move |req| {
                                let marker = marker.clone();
                                async move { upstream_request(req, marker).await }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service)
                                .with_upgrades()
                                .await;
                        });
                    }
                }
            }
        });
        Self {
            port,
            shutdown,
            task,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = timeout(Duration::from_secs(2), self.task).await;
    }
}

async fn upstream_request(
    req: Request<Incoming>,
    marker: String,
) -> Result<Response<TestBody>, Infallible> {
    let path = req.uri().path().to_string();

    if path == "/ws" && req.headers().contains_key(UPGRADE) {
        return Ok(upstream_ws(req));
    }

    let response = if path.starts_with("/echo") {
        let collected = req.into_body().collect().await.unwrap().to_bytes();
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body(collected))
            .unwrap()
    } else if path.starts_with("/html") {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/html; charset=utf-8")
            .body(body("<head></head><link href=\"/style.css\">"))
            .unwrap()
    } else if path.starts_with("/redirect") {
        Response::builder()
            .status(StatusCode::FOUND)
            .header(LOCATION, "/login")
            .body(empty())
            .unwrap()
    } else if path.starts_with("/headers") {
        let mut map = serde_json::Map::new();
        for (name, value) in req.headers() {
            map.insert(
                name.to_string(),
                Value::String(String::from_utf8_lossy(value.as_bytes()).to_string()),
            );
        }
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/json")
            .body(body(serde_json::to_vec(&map).unwrap()))
            .unwrap()
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/plain")
            .body(body(format!("hello from {marker}")))
            .unwrap()
    };
    Ok(response)
}

fn upstream_ws(mut req: Request<Incoming>) -> Response<TestBody> {
    let key = req
        .headers()
        .get(SEC_WEBSOCKET_KEY)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let accept = derive_accept_key(key.as_bytes());
    let upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        if let Ok(upgraded) = upgrade.await {
            let ws =
                WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
            let (mut sink, mut stream) = ws.split();
            while let Some(Ok(message)) = stream.next().await {
                match message {
                    Message::Text(_) | Message::Binary(_) => {
                        if sink.send(message).await.is_err() {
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
        .body(empty())
        .unwrap()
}

async fn dashboard(relay: &TestRelay) -> Value {
    let (status, _, bytes) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        TUNNELS_API_PATH,
        None,
    )
    .await;
    assert_eq!(status, 200);
    serde_json::from_slice(&bytes).unwrap()
}

async fn wait_active(relay: &TestRelay, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let data = dashboard(relay).await;
        if data["active"]
            .as_array()
            .map(|rows| rows.iter().any(|row| row["subdomain"] == name))
            .unwrap_or(false)
        {
            return;
        }
        assert!(Instant::now() < deadline, "tunnel {name} never registered");
        sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_status(relay: &TestRelay, host: &str, status: StatusCode) -> Bytes {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (actual, _, bytes) = http_request(relay.port, host, Method::GET, "/hello", None).await;
        if actual == status {
            return bytes;
        }
        assert!(
            Instant::now() < deadline,
            "expected {status}, still getting {actual}"
        );
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn real_node_cli_end_to_end() {
    let Some(cli) = real_cli() else { return };
    let relay = TestRelay::start(Some(TOKEN)).await;
    let upstream = Upstream::start("first").await;
    let mut process = CliProcess::spawn(&cli, relay.port, upstream.port, TOKEN, "compat", false);

    wait_active(&relay, "compat").await;

    // GET via the subdomain Host header.
    let (status, _, bytes) = http_request(
        relay.port,
        &relay.host("compat"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"hello from first");

    // 5 MiB request body round-trip through the real CLI's local service.
    let payload: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let (status, _, echoed) = http_request(
        relay.port,
        &relay.host("compat"),
        Method::POST,
        "/echo",
        Some(Bytes::from(payload.clone())),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(echoed.len(), payload.len());
    assert_eq!(&echoed[..], &payload[..]);

    // Path mode.
    let (status, _, bytes) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/compat/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"hello from first");

    let (status, _, bytes) = http_request(
        relay.port,
        &relay.base_domain,
        Method::POST,
        "/_t/compat/echo",
        Some(Bytes::from_static(b"path-mode")),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"path-mode");

    // WebSocket echo through the tunnel. The real CLI only starts forwarding
    // WS frames once its local socket is open, so a frame sent in the first
    // few milliseconds can be dropped by the client; retry with the same
    // payload until the local side catches up.
    let mut ws = ws_connect(relay.port, &relay.host("compat"), "/ws").await;
    let mut echoed = None;
    for _ in 0..20 {
        ws.send(Message::Text("hello ws".into())).await.unwrap();
        match timeout(Duration::from_millis(500), ws.next()).await {
            Ok(Some(Ok(message))) => {
                echoed = Some(message);
                break;
            }
            Ok(Some(Err(err))) => panic!("websocket error: {err}"),
            Ok(None) => panic!("websocket stream ended"),
            Err(_) => continue,
        }
    }
    assert_eq!(echoed, Some(Message::Text("hello ws".into())));
    let _ = ws.close(None).await;

    // Killing the CLI makes the subdomain 502.
    process.kill();
    let bytes = wait_status(&relay, &relay.host("compat"), StatusCode::BAD_GATEWAY).await;
    assert!(String::from_utf8_lossy(&bytes)
        .to_lowercase()
        .contains("tunnel"));
    // History row exists after disconnect.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let data = dashboard(&relay).await;
        let found = data["history"]
            .as_array()
            .map(|rows| rows.iter().any(|row| row["subdomain"] == "compat"))
            .unwrap_or(false);
        if found {
            break;
        }
        assert!(Instant::now() < deadline, "history row never appeared");
        sleep(Duration::from_millis(100)).await;
    }

    upstream.stop().await;
    relay.stop().await;
}

#[tokio::test]
async fn real_node_cli_force_takeover() {
    let Some(cli) = real_cli() else { return };
    let relay = TestRelay::start(Some(TOKEN)).await;
    let first_upstream = Upstream::start("first").await;
    let second_upstream = Upstream::start("second").await;

    let mut first = CliProcess::spawn(
        &cli,
        relay.port,
        first_upstream.port,
        TOKEN,
        "compat",
        false,
    );
    wait_active(&relay, "compat").await;
    let (_, _, bytes) = http_request(
        relay.port,
        &relay.host("compat"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(&bytes[..], b"hello from first");

    let mut second = CliProcess::spawn(
        &cli,
        relay.port,
        second_upstream.port,
        TOKEN,
        "compat",
        true,
    );

    // The second CLI reclaims the name; traffic now reaches its upstream.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, _, bytes) = http_request(
            relay.port,
            &relay.host("compat"),
            Method::GET,
            "/hello",
            None,
        )
        .await;
        if status == 200 && &bytes[..] == b"hello from second" {
            break;
        }
        assert!(Instant::now() < deadline, "forced CLI never took over");
        sleep(Duration::from_millis(100)).await;
    }

    // Stop the evicted CLI before it can reconnect and steal the name back.
    first.kill();
    sleep(Duration::from_millis(300)).await;
    let (status, _, bytes) = http_request(
        relay.port,
        &relay.host("compat"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"hello from second");

    second.kill();
    first_upstream.stop().await;
    second_upstream.stop().await;
    relay.stop().await;
}

#[tokio::test]
async fn real_node_cli_rejects_protocol_v1() {
    let Some(_cli) = real_cli() else { return };
    let relay = TestRelay::start(Some(TOKEN)).await;
    let url = format!("ws://127.0.0.1:{}{}", relay.port, V2_CONNECT_PATH);
    let mut request: Request<()> = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert(AUTHORIZATION, format!("Bearer {TOKEN}").parse().unwrap());
    let (mut ws, _) = connect_async(request).await.unwrap();
    ws.send(Message::Text(
        json!({ "type": "register", "subdomain": "old", "protocolVersion": 1 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let mut saw_error = false;
    let mut close_code = None;
    for _ in 0..5 {
        match timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["type"] == "error" {
                    let message = value["message"].as_str().unwrap();
                    assert!(
                        message.contains("Protocol version mismatch"),
                        "unexpected error: {message}"
                    );
                    saw_error = true;
                }
            }
            Ok(Some(Ok(Message::Close(frame)))) => {
                close_code = frame.map(|frame| u16::from(frame.code));
                break;
            }
            Ok(Some(Err(_))) | Ok(None) => break,
            Ok(Some(Ok(_))) => {}
            Err(_) => break,
        }
    }
    assert!(saw_error, "expected a protocol-mismatch error");
    assert_eq!(close_code, Some(1002));
    relay.stop().await;
}

// ═══════════════════════════════════════════════════════════════════════
// Minimal Rust v2 client
// ═══════════════════════════════════════════════════════════════════════

#[derive(Clone)]
enum MockEvent {
    Text(Value),
    Frame {
        opcode: u8,
        id: String,
        payload: Bytes,
    },
    Closed,
}

enum MockCommand {
    Text(Value),
}

struct MockClient {
    commands: mpsc::UnboundedSender<MockCommand>,
    events: mpsc::UnboundedReceiver<MockEvent>,
    task: JoinHandle<()>,
}

impl MockClient {
    fn send_text(&self, value: Value) {
        let _ = self.commands.send(MockCommand::Text(value));
    }
}

impl Drop for MockClient {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Inflight {
    path: String,
    headers: Value,
    chunks: Vec<u8>,
}

async fn mock_client(relay: &TestRelay, name: Option<&str>) -> MockClient {
    mock_client_with(relay, name, false, 2).await
}

async fn mock_client_with(
    relay: &TestRelay,
    name: Option<&str>,
    force: bool,
    protocol_version: u32,
) -> MockClient {
    let url = format!("ws://127.0.0.1:{}{}", relay.port, V2_CONNECT_PATH);
    let mut request: Request<()> = url.as_str().into_client_request().unwrap();
    if let Some(token) = &relay.token {
        request
            .headers_mut()
            .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    }
    let (ws, _) = connect_async(request).await.expect("v2 connect");
    let (sink, stream) = ws.split();
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();

    let register = json!({
        "type": "register",
        "subdomain": name,
        "protocolVersion": protocol_version,
        "force": force,
    });
    let task = tokio::spawn(mock_task(sink, stream, command_rx, event_tx, register));

    let mut client = MockClient {
        commands: command_tx,
        events: event_rx,
        task,
    };
    let registered = wait_text(&mut client, Duration::from_secs(5), |value| {
        value["type"] == "registered" || value["type"] == "error"
    })
    .await;
    assert_eq!(
        registered["type"], "registered",
        "registration failed: {registered}"
    );
    client
}

type MockSink = futures::stream::SplitSink<
    WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    Message,
>;
type MockStream =
    futures::stream::SplitStream<WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>>;

async fn mock_task(
    mut sink: MockSink,
    mut stream: MockStream,
    mut commands: mpsc::UnboundedReceiver<MockCommand>,
    events: mpsc::UnboundedSender<MockEvent>,
    register: Value,
) {
    if sink
        .send(Message::Text(register.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    let mut inflight: HashMap<String, Inflight> = HashMap::new();
    let mut ws_ids: HashSet<String> = HashSet::new();

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(MockCommand::Text(value)) => {
                        if sink.send(Message::Text(value.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let value: Value = match serde_json::from_str(&text) {
                            Ok(value) => value,
                            Err(_) => continue,
                        };
                        let _ = events.send(MockEvent::Text(value.clone()));
                        let kind = value["type"].as_str().unwrap_or("");
                        let id = value["id"].as_str().unwrap_or("").to_string();
                        match kind {
                            "request-head" => {
                                inflight.insert(id, Inflight {
                                    path: value["path"].as_str().unwrap_or("/").to_string(),
                                    headers: value["headers"].clone(),
                                    chunks: Vec::new(),
                                });
                            }
                            "request-end" => {
                                if let Some(request) = inflight.remove(&id) {
                                    respond(&mut sink, &id, request).await;
                                }
                            }
                            "request-abort" => {
                                inflight.remove(&id);
                            }
                            "ping" => {
                                let _ = sink.send(Message::Text(
                                    json!({"type": "pong"}).to_string().into()
                                )).await;
                            }
                            "ws-open" => {
                                ws_ids.insert(id.clone());
                                let _ = sink.send(Message::Text(
                                    json!({"type": "ws-opened", "id": id}).to_string().into()
                                )).await;
                            }
                            "ws-close" => {
                                ws_ids.remove(&id);
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        if data.len() < 2 {
                            continue;
                        }
                        let opcode = data[0];
                        let id_len = data[1] as usize;
                        if data.len() < 2 + id_len {
                            continue;
                        }
                        let id = String::from_utf8_lossy(&data[2..2 + id_len]).to_string();
                        let payload = data.slice(2 + id_len..);
                        let _ = events.send(MockEvent::Frame {
                            opcode,
                            id: id.clone(),
                            payload: payload.clone(),
                        });
                        if opcode == 0x01 {
                            if let Some(request) = inflight.get_mut(&id) {
                                request.chunks.extend_from_slice(&payload);
                            }
                        } else if (opcode == 0x03 || opcode == 0x04) && ws_ids.contains(&id) {
                            let frame = encode_frame(opcode, &id, &payload);
                            if sink.send(Message::Binary(frame.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
    let _ = events.send(MockEvent::Closed);
}

async fn respond(sink: &mut MockSink, id: &str, request: Inflight) {
    let path = request.path.as_str();
    let (status, headers, pieces): (u16, Value, Vec<Bytes>) = if path.contains("/echo") {
        (
            200,
            json!({"content-type": "application/octet-stream"}),
            chunk(&request.chunks),
        )
    } else if path.contains("/html") {
        (
            200,
            json!({"content-type": "text/html; charset=utf-8"}),
            vec![Bytes::from_static(
                b"<head></head><link href=\"/style.css\">",
            )],
        )
    } else if path.contains("/redirect") {
        (302, json!({"location": "/login"}), Vec::new())
    } else if path.contains("/headers") {
        (
            200,
            json!({"content-type": "application/json"}),
            vec![Bytes::from(serde_json::to_vec(&request.headers).unwrap())],
        )
    } else if path.contains("/big") {
        (
            200,
            json!({"content-type": "application/octet-stream"}),
            chunk(&vec![b'x'; 4 * 1024 * 1024]),
        )
    } else if path.contains("/tiny-multi") {
        (
            200,
            json!({"content-type": "text/plain"}),
            vec![Bytes::from_static(b"hello "), Bytes::from_static(b"world")],
        )
    } else if path.contains("/hang") {
        return;
    } else {
        (
            200,
            json!({"content-type": "text/plain"}),
            vec![Bytes::from_static(b"hello world")],
        )
    };

    let head = json!({"type": "response-head", "id": id, "status": status, "headers": headers});
    if sink
        .send(Message::Text(head.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    for piece in pieces {
        if sink
            .send(Message::Binary(encode_frame(0x02, id, &piece).into()))
            .await
            .is_err()
        {
            return;
        }
    }
    let _ = sink
        .send(Message::Text(
            json!({"type": "response-end", "id": id}).to_string().into(),
        ))
        .await;
}

fn chunk(data: &[u8]) -> Vec<Bytes> {
    data.chunks(64 * 1024).map(Bytes::copy_from_slice).collect()
}

fn encode_frame(opcode: u8, id: &str, payload: &[u8]) -> Vec<u8> {
    let id = id.as_bytes();
    let mut out = Vec::with_capacity(2 + id.len() + payload.len());
    out.push(opcode);
    out.push(id.len() as u8);
    out.extend_from_slice(id);
    out.extend_from_slice(payload);
    out
}

async fn wait_text(
    client: &mut MockClient,
    duration: Duration,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match timeout(remaining, client.events.recv()).await {
            Ok(Some(MockEvent::Text(value))) => {
                if predicate(&value) {
                    return value;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("mock client closed"),
            Err(_) => panic!("timed out waiting for a v2 control message"),
        }
    }
}

async fn try_wait_text(
    client: &mut MockClient,
    duration: Duration,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Option<Value> {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match timeout(remaining, client.events.recv()).await {
            Ok(Some(MockEvent::Text(value))) => {
                if predicate(&value) {
                    return Some(value);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => return None,
            Err(_) => return None,
        }
    }
}

async fn wait_frame(client: &mut MockClient, duration: Duration) -> (u8, String, Bytes) {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match timeout(remaining, client.events.recv()).await {
            Ok(Some(MockEvent::Frame {
                opcode,
                id,
                payload,
            })) => return (opcode, id, payload),
            Ok(Some(_)) => {}
            Ok(None) => panic!("mock client closed"),
            Err(_) => panic!("timed out waiting for a binary frame"),
        }
    }
}

// ── Rust v2 client tests (ported from relay/src/server.test.ts) ──

#[tokio::test]
async fn v2_proxies_get_headers_and_large_echo() {
    let relay = TestRelay::start(None).await;
    let _client = mock_client(&relay, Some("test")).await;

    let (status, _, bytes) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/test/tiny-multi",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"hello world");

    let (status, _, bytes) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/test/headers",
        None,
    )
    .await;
    assert_eq!(status, 200);
    let headers: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(headers["x-forwarded-proto"], "http");
    assert_eq!(headers["x-forwarded-host"], relay.base_domain);
    assert!(headers["x-forwarded-for"]
        .as_str()
        .unwrap()
        .contains("127.0.0.1"));
    assert!(headers["forwarded"]
        .as_str()
        .unwrap()
        .contains("proto=http"));

    let payload: Vec<u8> = (0..300 * 1024).map(|i| (i % 256) as u8).collect();
    let (status, _, echoed) = http_request(
        relay.port,
        &relay.base_domain,
        Method::POST,
        "/_t/test/echo",
        Some(Bytes::from(payload.clone())),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(echoed.len(), payload.len());
    assert_eq!(&echoed[..], &payload[..]);

    let (status, _, bytes) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/nope/",
        None,
    )
    .await;
    assert_eq!(status, 502);
    assert!(String::from_utf8_lossy(&bytes).contains("No tunnel found"));

    let data = dashboard(&relay).await;
    let active = data["active"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["subdomain"] == "test")
        .expect("active tunnel in dashboard");
    assert!(active["requestCount"].as_u64().unwrap() >= 3);

    relay.stop().await;
}

#[tokio::test]
async fn v2_path_mode_rewrites_and_warns_once() {
    let relay = TestRelay::start(None).await;
    let mut client = mock_client(&relay, Some("test")).await;

    let (status, headers, bytes) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/test/html",
        None,
    )
    .await;
    assert_eq!(status, 200);
    let expected =
        railgate_rewrite::rewrite_html(b"<head></head><link href=\"/style.css\">", "/_t/test");
    assert_eq!(
        &bytes[..],
        &expected[..],
        "v2 streaming writer must match the rewriter crate"
    );
    assert!(headers.get("content-length").is_none());

    let (status, headers, _) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/test/redirect",
        None,
    )
    .await;
    assert_eq!(status, 302);
    assert_eq!(headers.get(LOCATION).unwrap(), "/_t/test/login");
    assert_eq!(headers.get(SET_COOKIE), None, "mock did not set a cookie");

    // One prefix-escape advisory per session.
    let referer = format!("http://{}/_t/test/page", relay.base_domain);
    http_request_with_headers(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/api/data",
        None,
        &[("referer", referer.as_str())],
    )
    .await;
    let notice = wait_text(&mut client, Duration::from_secs(3), |value| {
        value["type"] == "notice"
    })
    .await;
    assert_eq!(notice["code"], "path-escape");

    http_request_with_headers(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/api/more",
        None,
        &[("referer", referer.as_str())],
    )
    .await;
    let second = try_wait_text(&mut client, Duration::from_millis(400), |value| {
        value["type"] == "notice"
    })
    .await;
    assert!(second.is_none(), "second escape must not warn");

    relay.stop().await;
}

#[tokio::test]
async fn v2_websocket_echo_through_the_single_socket() {
    let relay = TestRelay::start(None).await;
    let _client = mock_client(&relay, Some("ws")).await;

    let mut ws = ws_connect(relay.port, &relay.host("ws"), "/ws").await;
    ws.send(Message::Text("hello ws".into())).await.unwrap();
    let echoed = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("echo timed out")
        .expect("stream ended")
        .expect("ws error");
    assert_eq!(echoed, Message::Text("hello ws".into()));

    ws.send(Message::Binary(Bytes::from_static(b"bytes")))
        .await
        .unwrap();
    let echoed = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("binary echo timed out")
        .expect("stream ended")
        .expect("ws error");
    assert_eq!(echoed, Message::Binary(Bytes::from_static(b"bytes")));

    let _ = ws.close(None).await;
    relay.stop().await;
}

#[tokio::test]
async fn v2_times_out_when_the_client_never_responds() {
    let relay = TestRelay::start_with(None, 100 * 1024 * 1024, Duration::from_millis(300)).await;
    let _client = mock_client(&relay, Some("hang")).await;

    let (status, _, bytes) =
        http_request(relay.port, &relay.host("hang"), Method::GET, "/hang", None).await;
    assert_eq!(status, 504);
    assert_eq!(&bytes[..], b"Tunnel request timed out\n");
    relay.stop().await;
}

#[tokio::test]
async fn v2_enforces_the_request_body_limit() {
    let relay = TestRelay::start_with(None, 1024, Duration::from_secs(5)).await;
    let _client = mock_client(&relay, Some("limit")).await;

    let (status, _, bytes) = http_request(
        relay.port,
        &relay.host("limit"),
        Method::POST,
        "/echo",
        Some(Bytes::from(vec![b'x'; 4096])),
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(&bytes[..], b"Request body too large\n");
    relay.stop().await;
}

#[tokio::test]
async fn v2_client_flow_pause_stops_reading_the_upload() {
    let relay = TestRelay::start(None).await;
    let mut client = mock_client(&relay, Some("flow")).await;

    let port = relay.port;
    let host = relay.host("flow");
    let payload: Vec<u8> = (0..16 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let total_frames = payload.len().div_ceil(64 * 1024);
    let expected = payload.clone();
    let visitor = tokio::spawn(async move {
        http_request(
            port,
            &host,
            Method::POST,
            "/echo",
            Some(Bytes::from(payload)),
        )
        .await
    });

    let (opcode, id, _) = wait_frame(&mut client, Duration::from_secs(5)).await;
    assert_eq!(opcode, 0x01);
    client.send_text(json!({"type": "flow-pause", "id": id}));

    // Frames already handed to the writer drain; after a quiet period no new
    // upload frames may arrive until resume.
    let mut consumed = 1usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "flow-pause never took effect");
        match timeout(Duration::from_millis(400), client.events.recv()).await {
            Ok(Some(MockEvent::Frame {
                opcode: 0x01,
                id: frame_id,
                ..
            })) if frame_id == id => consumed += 1,
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert!(
        consumed < total_frames,
        "relay read the whole upload ({consumed}/{total_frames} frames) despite flow-pause"
    );

    client.send_text(json!({"type": "flow-resume", "id": id}));
    let (status, _, echoed) = timeout(Duration::from_secs(60), visitor)
        .await
        .expect("visitor timed out")
        .expect("visitor task panicked");
    assert_eq!(status, 200);
    assert_eq!(echoed.len(), expected.len());
    assert_eq!(&echoed[..], &expected[..]);

    relay.stop().await;
}

#[tokio::test]
async fn v2_pauses_a_slow_visitor_and_resumes() {
    let relay = TestRelay::start(None).await;
    let mut client = mock_client(&relay, Some("slow")).await;

    // Open the request but do not poll the response body yet.
    let stream = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = Request::builder()
        .method(Method::GET)
        .uri("/big")
        .header(HOST, relay.host("slow"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);

    let pause = wait_text(&mut client, Duration::from_secs(5), |value| {
        value["type"] == "flow-pause"
    })
    .await;
    assert!(pause["id"].is_string());

    let collected = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(collected.len(), 4 * 1024 * 1024);
    let resume = wait_text(&mut client, Duration::from_secs(5), |value| {
        value["type"] == "flow-resume"
    })
    .await;
    assert_eq!(resume["id"], pause["id"]);

    relay.stop().await;
}

#[tokio::test]
async fn v2_force_and_conflicts_share_the_v3_namespace() {
    let relay = TestRelay::start(None).await;
    let v3 = connect_tunnel(&relay, vec![http_spec("web", Some("shared"))], "v3").await;

    // Without force a v2 client cannot take a v3 tunnel's name.
    let mut conflicting = mock_client_with_raw(&relay, Some("shared"), false, 2).await;
    let error = wait_text(&mut conflicting, Duration::from_secs(3), |value| {
        value["type"] == "error"
    })
    .await;
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("already in use"));
    drop(conflicting);

    let _v2 = mock_client_with(&relay, Some("shared"), true, 2).await;

    // The registry now routes to the v2 tunnel.
    let (status, _, bytes) = http_request(
        relay.port,
        &relay.host("shared"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"hello world");

    let mut v3 = v3;
    let notice = timeout(Duration::from_secs(3), v3.events.recv())
        .await
        .expect("v3 reclaim notice")
        .expect("v3 control alive");
    match notice {
        RelayControl::Notice { message, .. } => assert!(message.contains("reclaimed")),
        other => panic!("unexpected v3 control message: {other:?}"),
    }

    relay.stop().await;
}

#[tokio::test]
async fn v3_force_evicts_a_v2_tunnel() {
    let relay = TestRelay::start(None).await;
    let mut v2 = mock_client(&relay, Some("cross")).await;
    let (status, _, bytes) = http_request(
        relay.port,
        &relay.host("cross"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"hello world");

    let mut spec = http_spec("web", Some("cross"));
    spec.force = true;
    let _v3 = connect_tunnel(&relay, vec![spec], "v3force").await;

    // The v2 session is told it lost the name, then the route flips to v3.
    let notice = wait_text(&mut v2, Duration::from_secs(3), |value| {
        value["type"] == "notice"
    })
    .await;
    assert!(notice["message"].as_str().unwrap().contains("reclaimed"));

    let (status, _, bytes) = http_request(
        relay.port,
        &relay.host("cross"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], b"hello");

    relay.stop().await;
}

#[tokio::test]
async fn v2_conflicts_and_history() {
    let relay = TestRelay::start(None).await;
    let _first = mock_client(&relay, Some("dup")).await;

    let mut second = mock_client_with_raw(&relay, Some("dup"), false, 2).await;
    let error = wait_text(&mut second, Duration::from_secs(3), |value| {
        value["type"] == "error"
    })
    .await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("already in use"),
        "unexpected error: {error}"
    );
    drop(second);

    let gone = mock_client(&relay, Some("gone")).await;
    drop(gone);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let data = dashboard(&relay).await;
        assert!(
            !data["active"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["subdomain"] == "gone"),
            "gone tunnel still active"
        );
        if data["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["subdomain"] == "gone")
        {
            break;
        }
        assert!(Instant::now() < deadline, "history row never appeared");
        sleep(Duration::from_millis(100)).await;
    }

    relay.stop().await;
}

/// Like [`mock_client_with`] but returns on an `error` reply instead of
/// asserting registration succeeded.
async fn mock_client_with_raw(
    relay: &TestRelay,
    name: Option<&str>,
    force: bool,
    protocol_version: u32,
) -> MockClient {
    let url = format!("ws://127.0.0.1:{}{}", relay.port, V2_CONNECT_PATH);
    let mut request: Request<()> = url.as_str().into_client_request().unwrap();
    if let Some(token) = &relay.token {
        request
            .headers_mut()
            .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    }
    let (ws, _) = connect_async(request).await.unwrap();
    let (sink, stream) = ws.split();
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let register = json!({
        "type": "register",
        "subdomain": name,
        "protocolVersion": protocol_version,
        "force": force,
    });
    let task = tokio::spawn(mock_task(sink, stream, command_rx, event_tx, register));
    MockClient {
        commands: command_tx,
        events: event_rx,
        task,
    }
}

#[tokio::test]
async fn v2_rejects_the_reserved_dashboard_subdomain() {
    let relay = TestRelay::start(None).await;
    let mut client = mock_client_with_raw(&relay, Some("dashboard"), false, 2).await;
    let error = wait_text(&mut client, Duration::from_secs(3), |value| {
        value["type"] == "error"
    })
    .await;
    assert!(error["message"].as_str().unwrap().contains("reserved"));
    relay.stop().await;
}

#[tokio::test]
async fn v2_requires_bearer_auth() {
    let relay = TestRelay::start(Some(TOKEN)).await;
    let url = format!("ws://127.0.0.1:{}{}", relay.port, V2_CONNECT_PATH);
    let request: Request<()> = url.as_str().into_client_request().unwrap();
    match connect_async(request).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected 401, got {other:?}"),
    }
    relay.stop().await;
}
