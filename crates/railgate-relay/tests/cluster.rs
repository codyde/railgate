//! Three-replica cluster tests: cross-replica forwarding, WebSocket and path
//! mode hops, loop prevention, conflicts/eviction and the cluster dashboard.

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
use railgate_client::{ClientConfig, ClientEvent, LocalTunnel, ReconnectPolicy};
use support::{
    connect_tunnel, http_request, http_request_with_headers, http_spec, try_connect, ws_connect,
    TestRelay,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;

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
    let (tx, events) = mpsc::channel(128);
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

async fn wait_registered(
    events: &mut mpsc::Receiver<ClientEvent>,
) -> Vec<railgate_proto::RegisteredTunnel> {
    timeout(Duration::from_secs(20), async {
        loop {
            match events.recv().await.expect("client events") {
                ClientEvent::Registered { tunnels, .. } => return tunnels,
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for registration")
}

fn fast_reconnect() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(50),
        max_delay: Duration::from_millis(200),
        max_attempts: 20,
        jitter: 0.0,
    }
}

#[tokio::test]
async fn three_replicas_forward_http_websocket_path_mode_and_cluster_dashboard() {
    // Reserve all three ports first so every replica can be configured with
    // the complete peer list before any of them starts accepting.
    let mut listeners = Vec::new();
    for _ in 0..3 {
        listeners.push(TcpListener::bind(("127.0.0.1", 0)).await.unwrap());
    }
    let ports: Vec<u16> = listeners
        .iter()
        .map(|listener| listener.local_addr().unwrap().port())
        .collect();
    let urls: Vec<String> = ports
        .iter()
        .map(|port| format!("http://127.0.0.1:{port}"))
        .collect();

    let mut relays = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() {
        let own = urls[index].clone();
        let peers = urls.clone();
        let secret = "peer-secret".to_string();
        relays.push(
            TestRelay::start_bound(listener, None, move |cfg| {
                cfg.peers = peers;
                cfg.peer_secret = Some(secret);
                cfg.self_addr = Some(own);
            })
            .await,
        );
    }
    let relay_a = &relays[0];
    let relay_b = &relays[1];
    let relay_c = &relays[2];

    let (upstream, local) = spawn_upstream().await;
    let mut client = spawn_client(ClientConfig {
        relay_url: urls[0].clone(),
        token: None,
        tunnels: vec![LocalTunnel::http("web", upstream.to_string()).with_name("cluster-web")],
        reconnect: fast_reconnect(),
        ca_file: None,
    });
    let tunnels = wait_registered(&mut client.events).await;
    assert_eq!(tunnels[0].name, "cluster-web");

    // GET through B and C.
    for relay in [relay_b, relay_c] {
        let (status, _, body) = http_request(
            relay.port,
            &relay.host("cluster-web"),
            Method::GET,
            "/hello",
            None,
        )
        .await;
        assert_eq!(status, 200, "replica {} GET", relay.port);
        assert_eq!(&body[..], b"hello from local");
    }

    // 5 MiB POST through B.
    let payload: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let (status, _, echoed) = http_request(
        relay_b.port,
        &relay_b.host("cluster-web"),
        Method::POST,
        "/echo",
        Some(Bytes::from(payload.clone())),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&echoed[..], &payload[..]);

    // WebSocket echo through B.
    let mut ws = ws_connect(relay_b.port, &relay_b.host("cluster-web"), "/ws").await;
    ws.send(Message::Text("through a peer".into()))
        .await
        .unwrap();
    let echoed = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("websocket timeout")
        .expect("websocket ended")
        .expect("websocket error");
    assert_eq!(echoed, Message::Text("through a peer".into()));
    let _ = ws.close(None).await;

    // Path mode through C.
    let (status, _, body) = http_request(
        relay_c.port,
        &relay_c.base_domain,
        Method::GET,
        "/_t/cluster-web/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello from local");

    // Cluster dashboard through B lists A's tunnel with a replica label.
    let (status, _, body) = http_request(
        relay_b.port,
        &relay_b.base_domain,
        Method::GET,
        "/_railgate/api/tunnels?cluster=1",
        None,
    )
    .await;
    assert_eq!(status, 200);
    let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let entry = data["active"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["subdomain"] == "cluster-web")
        .expect("cluster tunnel listed");
    assert!(
        entry["replica"].is_string(),
        "cluster entries need a replica: {entry}"
    );

    // Loop prevention: an already-hopped request must not be forwarded again.
    let (status, _, _) = http_request_with_headers(
        relay_b.port,
        &relay_b.host("missing-tunnel"),
        Method::GET,
        "/",
        None,
        &[("x-railgate-hop", "1")],
    )
    .await;
    assert_eq!(status, 502);

    // Bad peer secret is rejected.
    let (status, _, _) = http_request_with_headers(
        relay_b.port,
        &relay_b.base_domain,
        Method::GET,
        "/_railgate/internal/owner/cluster-web",
        None,
        &[("x-railgate-peer-secret", "wrong")],
    )
    .await;
    assert_eq!(status, 401);

    // Cross-replica name conflict and force eviction.
    let err = match try_connect(
        relay_b,
        vec![http_spec("dup", Some("cluster-web"))],
        "mock-conflict",
    )
    .await
    {
        Ok(_) => panic!("duplicate name must conflict across replicas"),
        Err(err) => err,
    };
    assert!(err.contains("already in use"), "unexpected error: {err}");

    let mut forced = http_spec("dup", Some("cluster-web"));
    forced.force = true;
    let _mock = connect_tunnel(relay_b, vec![forced], "mock-owner").await;

    // A no longer owns the name; its request path must hop to B.
    let (status, headers, _) = http_request(
        relay_a.port,
        &relay_a.host("cluster-web"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("x-upstream").unwrap().to_str().unwrap(),
        "mock-owner"
    );

    client.stop().await;
    local.stop().await;
    for relay in relays {
        relay.stop().await;
    }
}

// ── Local upstream used by the real client ──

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

async fn spawn_upstream() -> (SocketAddr, Stoppable) {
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

async fn local_http(req: Request<Incoming>) -> Result<Response<support::TestBody>, Infallible> {
    let path = req.uri().path().to_string();
    if path.ends_with("/ws") && req.headers().contains_key(UPGRADE) {
        return Ok(local_ws(req));
    }
    if path.ends_with("/echo") {
        let body = req.into_body().collect().await.unwrap().to_bytes();
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(support::full(body))
            .unwrap());
    }
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/plain")
        .body(support::full("hello from local"))
        .unwrap())
}

fn local_ws(mut req: Request<Incoming>) -> Response<support::TestBody> {
    let key = req
        .headers()
        .get(SEC_WEBSOCKET_KEY)
        .and_then(|value| value.to_str().ok())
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
