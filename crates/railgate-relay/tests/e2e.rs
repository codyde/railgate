//! Real end-to-end tests: a real `railgate_client` against the real relay,
//! with local HTTP/WebSocket/TCP services and an external echo client.

mod support;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{CONNECTION, CONTENT_TYPE, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, UPGRADE};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use railgate_client::{ClientConfig, ClientEvent, ConnectConfig, LocalTunnel, ReconnectPolicy};
use railgate_proto::RequestLog;
use support::{http_request, ws_connect, TestBody, TestRelay};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;

fn fast_reconnect() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(50),
        max_delay: Duration::from_millis(200),
        max_attempts: 40,
        jitter: 0.0,
    }
}

struct RunningClient {
    events: mpsc::Receiver<ClientEvent>,
    shutdown: CancellationToken,
    task: JoinHandle<anyhow::Result<()>>,
}

impl RunningClient {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = timeout(Duration::from_secs(10), self.task).await;
    }
}

fn spawn_client(cfg: ClientConfig) -> RunningClient {
    let (tx, events) = mpsc::channel(256);
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let task =
        tokio::spawn(async move { railgate_client::run(cfg, tx, token.cancelled_owned()).await });
    RunningClient {
        events,
        shutdown,
        task,
    }
}

fn spawn_connect(cfg: ConnectConfig) -> RunningClient {
    let (tx, events) = mpsc::channel(256);
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let task = tokio::spawn(async move {
        railgate_client::run_connect(cfg, tx, token.cancelled_owned()).await
    });
    RunningClient {
        events,
        shutdown,
        task,
    }
}

async fn wait_registered(
    events: &mut mpsc::Receiver<ClientEvent>,
) -> Vec<railgate_proto::RegisteredTunnel> {
    timeout(Duration::from_secs(20), async {
        loop {
            match events.recv().await.expect("client event stream") {
                ClientEvent::Registered { tunnels, .. } => return tunnels,
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for registration")
}

async fn wait_request(
    events: &mut mpsc::Receiver<ClientEvent>,
    method: &str,
    path: &str,
) -> RequestLog {
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.expect("client event stream") {
                ClientEvent::Request(log) if log.method == method && log.path == path => {
                    return log;
                }
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {method} {path} RequestLog"))
}

async fn wait_disconnected(events: &mut mpsc::Receiver<ClientEvent>) -> String {
    timeout(Duration::from_secs(15), async {
        loop {
            match events.recv().await.expect("client event stream") {
                ClientEvent::Disconnected { reason } => return reason,
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for disconnect")
}

async fn wait_listening(events: &mut mpsc::Receiver<ClientEvent>) -> SocketAddr {
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.expect("client event stream") {
                ClientEvent::Listening { addr } => return addr,
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for listener")
}

async fn wait_connect_failed(events: &mut mpsc::Receiver<ClientEvent>) -> String {
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.expect("client event stream") {
                ClientEvent::ConnectFailed { error, .. } => return error,
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for ConnectFailed")
}

struct Stoppable {
    close: CancellationToken,
    task: JoinHandle<()>,
}

impl Stoppable {
    async fn stop(self) {
        self.close.cancel();
        let _ = timeout(Duration::from_secs(5), self.task).await;
    }
}

async fn spawn_http_server() -> (SocketAddr, Stoppable) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let close = CancellationToken::new();
    let token = close.clone();
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        connections.spawn(async move {
                            let service = service_fn(local_http);
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service)
                                .with_upgrades()
                                .await;
                        });
                    }
                }
            }
        }
        connections.abort_all();
    });
    (addr, Stoppable { close, task })
}

fn text(body: impl Into<Bytes>) -> Response<TestBody> {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/plain")
        .body(support::full(body))
        .unwrap()
}

async fn local_http(req: Request<Incoming>) -> Result<Response<TestBody>, Infallible> {
    let path = req.uri().path().to_string();
    let response = if path.ends_with("/ws") && req.headers().contains_key(UPGRADE) {
        return Ok(local_ws(req));
    } else if path.ends_with("/echo") {
        let body = req.into_body().collect().await.unwrap().to_bytes();
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(support::full(body))
            .unwrap()
    } else if path.ends_with("/big-html") {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/html; charset=utf-8")
            .body(support::full(big_html()))
            .unwrap()
    } else if path.ends_with("/hello") {
        text("hello from local")
    } else {
        text("local fallback")
    };
    Ok(response)
}

/// Deterministic ~1 MiB HTML page with plenty of root-absolute URLs.
fn big_html() -> Vec<u8> {
    let mut html = String::with_capacity(1_200_000);
    html.push_str(
        "<!DOCTYPE html><html><head><link rel=\"stylesheet\" href=\"/assets/app.css\"></head><body>\n",
    );
    for i in 0..9000 {
        html.push_str(&format!(
            "<div class=\"row\"><a href=\"/page/{i}\">Page {i}</a><img src=\"/img/{i}.png\" srcset=\"/img/{i}@2x.png 2x\"><form action=\"/submit/{i}\"></form></div>\n"
        ));
    }
    html.push_str("<a href=\"//cdn.example/keep\">cdn</a></body></html>\n");
    html.into_bytes()
}

fn local_ws(mut req: Request<Incoming>) -> Response<TestBody> {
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
        .body(support::empty())
        .unwrap()
}

async fn spawn_tcp_echo() -> (SocketAddr, Stoppable) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let close = CancellationToken::new();
    let token = close.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                accepted = listener.accept() => {
                    if let Ok((socket, _)) = accepted {
                        tokio::spawn(echo_connection(socket));
                    }
                }
            }
        }
    });
    (addr, Stoppable { close, task })
}

async fn echo_connection(socket: TcpStream) {
    let (mut reader, mut writer) = socket.into_split();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if writer.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[tokio::test]
async fn real_client_http_websocket_and_request_logs() {
    let relay = TestRelay::start(None).await;
    let (local_addr, local) = spawn_http_server().await;

    let mut client = spawn_client(ClientConfig {
        relay_url: format!("http://127.0.0.1:{}", relay.port),
        token: None,
        tunnels: vec![LocalTunnel::http("web", local_addr.to_string()).with_name("e2e-http")],
        reconnect: fast_reconnect(),
        ca_file: None,
    });

    let tunnels = wait_registered(&mut client.events).await;
    assert_eq!(tunnels.len(), 1);
    assert_eq!(tunnels[0].name, "e2e-http");
    assert_eq!(tunnels[0].kind, "http");
    let host = relay.host("e2e-http");

    let (status, _, body) = http_request(relay.port, &host, Method::GET, "/hello", None).await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello from local");

    let payload: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let (status, _, echoed) = http_request(
        relay.port,
        &host,
        Method::POST,
        "/echo",
        Some(Bytes::from(payload.clone())),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&echoed[..], &payload[..]);

    let log = wait_request(&mut client.events, "POST", "/echo").await;
    assert_eq!(log.status, 200);
    assert_eq!(log.bytes_out, payload.len() as u64);

    let mut ws = ws_connect(relay.port, &host, "/ws").await;
    ws.send(Message::Text("through the real client".into()))
        .await
        .unwrap();
    let echoed = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("websocket echo timeout")
        .expect("websocket ended")
        .expect("websocket error");
    assert_eq!(echoed, Message::Text("through the real client".into()));
    let _ = ws.close(None).await;

    client.stop().await;
    local.stop().await;
    relay.stop().await;
}

#[tokio::test]
async fn real_client_tcp_tunnel_streams_fifty_mib() {
    use sha2::{Digest, Sha256};

    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.tcp_ports = Some("61500-61600".to_string());
        cfg.tcp_host = Some("127.0.0.1".to_string());
    })
    .await;
    let (echo_addr, echo) = spawn_tcp_echo().await;

    let mut client = spawn_client(ClientConfig {
        relay_url: format!("http://127.0.0.1:{}", relay.port),
        token: None,
        tunnels: vec![LocalTunnel::tcp("tcp", echo_addr.to_string()).with_name("e2e-tcp")],
        reconnect: fast_reconnect(),
        ca_file: None,
    });

    let tunnels = wait_registered(&mut client.events).await;
    let tunnel = tunnels.iter().find(|t| t.kind == "tcp").unwrap();
    assert_eq!(tunnel.name, "e2e-tcp");
    let tcp_addr = tunnel.tcp_addr.clone().expect("tcp_addr");
    assert!(tcp_addr.starts_with("127.0.0.1:"), "tcp_addr: {tcp_addr}");

    let mut socket = TcpStream::connect(&tcp_addr).await.unwrap();
    let mut sent_hash = Sha256::new();
    let mut received_hash = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut back = vec![0u8; chunk.len()];
    for round in 0..800 {
        for (i, byte) in chunk.iter_mut().enumerate() {
            *byte = ((round * 31 + i) % 251) as u8;
        }
        sent_hash.update(&chunk);
        socket.write_all(&chunk).await.unwrap();
        socket.read_exact(&mut back).await.unwrap();
        received_hash.update(&back);
    }
    assert_eq!(
        format!("{:x}", sent_hash.finalize()),
        format!("{:x}", received_hash.finalize()),
        "50 MiB must round-trip intact"
    );

    let (status, _, body) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_railgate/api/tunnels",
        None,
    )
    .await;
    assert_eq!(status, 200);
    let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let active = data["active"].as_array().unwrap();
    let entry = active
        .iter()
        .find(|entry| entry["subdomain"] == "e2e-tcp")
        .expect("tcp tunnel in dashboard");
    assert_eq!(entry["kind"], "tcp");
    assert_eq!(entry["tcpAddr"], tcp_addr);
    assert!(entry["requestCount"].as_u64().unwrap() >= 1);

    let port: u16 = tcp_addr.rsplit(':').next().unwrap().parse().unwrap();
    client.stop().await;

    // Session end must release the public listener/port.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (_, _, body) = http_request(
            relay.port,
            &relay.base_domain,
            Method::GET,
            "/_railgate/api/tunnels",
            None,
        )
        .await;
        let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let still_active = data["active"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["subdomain"] == "e2e-tcp");
        if !still_active {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "tcp tunnel still active after session end"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut replacement = LocalTunnel::tcp("tcp2", echo_addr.to_string()).with_name("e2e-tcp2");
    replacement.spec.kind = railgate_proto::TunnelKind::Tcp {
        remote_port: Some(port),
        allow_ips: Vec::new(),
    };
    let mut client = spawn_client(ClientConfig {
        relay_url: format!("http://127.0.0.1:{}", relay.port),
        token: None,
        tunnels: vec![replacement],
        reconnect: fast_reconnect(),
        ca_file: None,
    });
    let tunnels = wait_registered(&mut client.events).await;
    let expected_addr = format!("127.0.0.1:{port}");
    assert_eq!(
        tunnels[0].tcp_addr.as_deref(),
        Some(expected_addr.as_str()),
        "the released port must be reusable"
    );

    client.stop().await;
    echo.stop().await;
    relay.stop().await;
}

#[tokio::test]
async fn real_client_path_mode_streams_one_mib_html() {
    let relay = TestRelay::start(None).await;
    let (local_addr, local) = spawn_http_server().await;

    let mut client = spawn_client(ClientConfig {
        relay_url: format!("http://127.0.0.1:{}", relay.port),
        token: None,
        tunnels: vec![LocalTunnel::http("web", local_addr.to_string()).with_name("e2e-path")],
        reconnect: fast_reconnect(),
        ca_file: None,
    });
    let tunnels = wait_registered(&mut client.events).await;
    assert_eq!(tunnels[0].name, "e2e-path");

    let original = big_html();
    assert!(original.len() > 1_000_000, "page should be ~1 MiB");
    let expected = railgate_rewrite::rewrite_html(&original, "/_t/e2e-path");

    let (status, headers, body) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/e2e-path/big-html",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert!(headers.get("content-length").is_none());
    assert_eq!(body.len(), expected.len());
    assert_eq!(&body[..], &expected[..]);

    client.stop().await;
    local.stop().await;
    relay.stop().await;
}

#[tokio::test]
async fn real_client_connect_allowed_denied_and_disabled() {
    let (allowed_addr, allowed_echo) = spawn_tcp_echo().await;
    let (denied_addr, denied_echo) = spawn_tcp_echo().await;

    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.connect_allow = vec![format!("127.0.0.1:{}", allowed_addr.port())];
    })
    .await;
    let relay_url = format!("http://127.0.0.1:{}", relay.port);

    // Allowed target.
    let mut allowed = spawn_connect(ConnectConfig {
        relay_url: relay_url.clone(),
        token: None,
        target: allowed_addr.to_string(),
        listen: "127.0.0.1:0".parse().unwrap(),
        reconnect: fast_reconnect(),
        ca_file: None,
    });
    let listen = wait_listening(&mut allowed.events).await;
    let mut socket = TcpStream::connect(listen).await.unwrap();
    socket.write_all(b"ping through connect").await.unwrap();
    let mut echoed = vec![0u8; "ping through connect".len()];
    socket.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"ping through connect");
    drop(socket);

    // Denied target: reachable locally, but not on the allow-list.
    let mut denied = spawn_connect(ConnectConfig {
        relay_url: relay_url.clone(),
        token: None,
        target: denied_addr.to_string(),
        listen: "127.0.0.1:0".parse().unwrap(),
        reconnect: fast_reconnect(),
        ca_file: None,
    });
    let listen = wait_listening(&mut denied.events).await;
    let mut socket = TcpStream::connect(listen).await.unwrap();
    let _ = socket.write_all(b"denied").await;
    let error = wait_connect_failed(&mut denied.events).await;
    assert!(
        error.contains("not allowed"),
        "unexpected connect error: {error}"
    );

    // Disabled: no RAILGATE_CONNECT_ALLOW at all.
    let disabled_relay = TestRelay::start(None).await;
    let mut disabled = spawn_connect(ConnectConfig {
        relay_url: format!("http://127.0.0.1:{}", disabled_relay.port),
        token: None,
        target: allowed_addr.to_string(),
        listen: "127.0.0.1:0".parse().unwrap(),
        reconnect: fast_reconnect(),
        ca_file: None,
    });
    let listen = wait_listening(&mut disabled.events).await;
    let mut socket = TcpStream::connect(listen).await.unwrap();
    let _ = socket.write_all(b"disabled").await;
    let error = wait_connect_failed(&mut disabled.events).await;
    assert!(
        error.contains("connect is disabled"),
        "unexpected connect error: {error}"
    );

    allowed.stop().await;
    denied.stop().await;
    disabled.stop().await;
    allowed_echo.stop().await;
    denied_echo.stop().await;
    relay.stop().await;
    disabled_relay.stop().await;
}

#[tokio::test]
async fn real_client_reconnects_with_the_same_name_after_relay_restart() {
    let relay = TestRelay::start(None).await;
    let port = relay.port;
    let (local_addr, local) = spawn_http_server().await;

    let mut client = spawn_client(ClientConfig {
        relay_url: format!("http://127.0.0.1:{}", port),
        token: None,
        tunnels: vec![LocalTunnel::http("web", local_addr.to_string()).with_name("e2e-restart")],
        reconnect: fast_reconnect(),
        ca_file: None,
    });

    let tunnels = wait_registered(&mut client.events).await;
    assert_eq!(tunnels[0].name, "e2e-restart");
    let (status, _, body) = http_request(
        port,
        &relay.host("e2e-restart"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello from local");

    relay.stop().await;
    let reason = wait_disconnected(&mut client.events).await;
    assert!(!reason.is_empty());

    let relay = TestRelay::start_on(port, None).await;
    let tunnels = wait_registered(&mut client.events).await;
    assert_eq!(tunnels[0].name, "e2e-restart");
    let (status, _, body) = http_request(
        port,
        &relay.host("e2e-restart"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello from local");

    client.stop().await;
    local.stop().await;
    relay.stop().await;
}
