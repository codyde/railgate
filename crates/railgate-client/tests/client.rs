//! Integration tests for `railgate-client`, driven by a fake relay that speaks
//! `railgate-proto` directly.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use railgate_client::{
    run, run_connect, ClientConfig, ClientEvent, ConnectConfig, LocalTunnel, ReconnectPolicy,
};
use railgate_proto::{read_frame, write_frame, ConnectReply, RelayControl, RequestLog, StreamOpen};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

fn fast_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(20),
        max_delay: Duration::from_millis(100),
        max_attempts: 5,
        jitter: 0.0,
    }
}

fn exposed_config(relay: SocketAddr, tunnels: Vec<LocalTunnel>) -> ClientConfig {
    let mut cfg = ClientConfig::new(format!("http://{relay}"), tunnels);
    cfg.token = Some(common::TOKEN.to_string());
    cfg.reconnect = fast_policy();
    cfg
}

async fn bind_relay() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

async fn shutdown_client(client: JoinHandle<anyhow::Result<()>>, stop: oneshot::Sender<()>) {
    let _ = stop.send(());
    let result = tokio::time::timeout(Duration::from_secs(10), client)
        .await
        .expect("client did not stop after shutdown");
    result
        .expect("client task panicked")
        .expect("run returned an error");
}

/// Registration event, HTTP byte pipe, RequestLog forwarding and Notice
/// deduplication, plus graceful shutdown (relay sees the socket close).
#[tokio::test]
async fn registers_pipes_http_logs_and_shuts_down() {
    let (listener, relay_addr) = bind_relay().await;
    let backend = common::spawn_http_server(
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    )
    .await;

    let (events_tx, mut events) = mpsc::channel(64);
    let (stop_tx, stop_rx) = oneshot::channel();
    let cfg = exposed_config(
        relay_addr,
        vec![LocalTunnel::http("web", backend.to_string()).with_name("asked")],
    );
    let client = tokio::spawn(run(cfg, events_tx, async move {
        let _ = stop_rx.await;
    }));

    let relay = tokio::spawn(async move {
        let (ws, kill) = common::accept_ws(&listener, Some(common::TOKEN))
            .await
            .expect("websocket handshake");
        let mut session = common::start_session(
            ws,
            kill,
            vec![common::assigned_tunnel("web", "steady", "http")],
        )
        .await;

        assert_eq!(session.specs.len(), 1);
        assert_eq!(session.specs[0].id, "web");
        // The initial request carries the user-chosen name.
        assert_eq!(session.specs[0].name.as_deref(), Some("asked"));

        // Relay opens an HTTP stream; the client must pipe it verbatim.
        let mut stream = session.mux.open().await.unwrap();
        write_frame(
            &mut stream,
            &StreamOpen::Http {
                tunnel: "web".into(),
                peer: Some("203.0.113.9:4567".into()),
            },
        )
        .await
        .unwrap();
        stream
            .write_all(b"GET /hello HTTP/1.1\r\nHost: whatever\r\n\r\n")
            .await
            .unwrap();

        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response).to_string();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
        assert!(response.ends_with("hello"), "got: {response}");

        // Control-plane events: a request log, then two Notices with the same
        // code (the client must forward only the first).
        write_frame(
            &mut session.control_writer,
            &RelayControl::RequestLog(RequestLog {
                tunnel: "web".into(),
                method: "GET".into(),
                path: "/hello".into(),
                status: 200,
                duration_ms: 1.5,
                bytes_in: 40,
                bytes_out: 5,
            }),
        )
        .await
        .unwrap();
        write_frame(
            &mut session.control_writer,
            &RelayControl::Notice {
                message: "first advisory".into(),
                code: Some("advisory".into()),
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut session.control_writer,
            &RelayControl::Notice {
                message: "repeated advisory".into(),
                code: Some("advisory".into()),
            },
        )
        .await
        .unwrap();

        session.kill
    });

    let (relay_info, tunnels) = common::wait_registered(&mut events).await;
    assert_eq!(relay_info.base_domain, "test.local");
    assert_eq!(tunnels.len(), 1);
    assert_eq!(tunnels[0].name, "steady");
    assert_eq!(tunnels[0].url.as_deref(), Some("https://steady.test.local"));

    let ev = common::next_event(&mut events).await;
    match ev {
        ClientEvent::Request(log) => {
            assert_eq!(log.method, "GET");
            assert_eq!(log.path, "/hello");
            assert_eq!(log.status, 200);
        }
        other => panic!("expected Request event, got {other:?}"),
    }

    let ev = common::next_event(&mut events).await;
    match ev {
        ClientEvent::Notice { message, code } => {
            assert_eq!(message, "first advisory");
            assert_eq!(code.as_deref(), Some("advisory"));
        }
        other => panic!("expected Notice event, got {other:?}"),
    }
    while let Some(event) = common::next_event_within(&mut events, Duration::from_millis(300)).await
    {
        if let ClientEvent::Notice { .. } = event {
            panic!("duplicate notice was not deduplicated: {event:?}");
        }
    }

    let kill = tokio::time::timeout(Duration::from_secs(10), relay)
        .await
        .expect("relay task timed out")
        .expect("relay task panicked");

    shutdown_client(client, stop_tx).await;
    assert!(
        common::wait_eof(&kill, Duration::from_secs(5)).await,
        "client did not close the WebSocket"
    );
}

/// 20 MiB in each direction over one TCP tunnel stream: byte-for-byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipes_twenty_mib_both_directions() {
    let (listener, relay_addr) = bind_relay().await;
    let echo = common::spawn_echo_server().await;

    let (events_tx, mut events) = mpsc::channel(16);
    let (stop_tx, stop_rx) = oneshot::channel();
    let cfg = exposed_config(relay_addr, vec![LocalTunnel::tcp("bulk", echo.to_string())]);
    let client = tokio::spawn(run(cfg, events_tx, async move {
        let _ = stop_rx.await;
    }));

    let relay = tokio::spawn(async move {
        let (ws, kill) = common::accept_ws(&listener, Some(common::TOKEN))
            .await
            .expect("websocket handshake");
        let session = common::start_session(
            ws,
            kill,
            vec![common::assigned_tunnel("bulk", "bulk", "tcp")],
        )
        .await;

        let mut stream = session.mux.open().await.unwrap();
        write_frame(
            &mut stream,
            &StreamOpen::Tcp {
                tunnel: "bulk".into(),
                peer: None,
            },
        )
        .await
        .unwrap();

        let payload: Arc<Vec<u8>> =
            Arc::new((0..20 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect());
        let (mut reader, mut writer) = tokio::io::split(stream);
        let to_write = payload.clone();
        let writer_task = tokio::spawn(async move {
            writer.write_all(&to_write[..]).await.unwrap();
            writer.shutdown().await.unwrap();
        });

        let mut echoed = vec![0u8; payload.len()];
        reader.read_exact(&mut echoed).await.unwrap();
        writer_task.await.unwrap();
        assert!(echoed == *payload, "echoed bytes differ from the payload");
    });

    let _ = common::wait_registered(&mut events).await;
    tokio::time::timeout(Duration::from_secs(120), relay)
        .await
        .expect("20 MiB transfer timed out")
        .expect("relay task panicked");

    shutdown_client(client, stop_tx).await;
}

/// A dead local target yields a readable 502 and a single LocalUnreachable.
#[tokio::test]
async fn responds_502_when_local_target_is_down() {
    let (listener, relay_addr) = bind_relay().await;
    let port = common::unused_port().await;
    let target = format!("127.0.0.1:{port}");

    let (events_tx, mut events) = mpsc::channel(64);
    let (stop_tx, stop_rx) = oneshot::channel();
    let cfg = exposed_config(relay_addr, vec![LocalTunnel::http("web", target.clone())]);
    let client = tokio::spawn(run(cfg, events_tx, async move {
        let _ = stop_rx.await;
    }));

    let relay = tokio::spawn(async move {
        let (ws, kill) = common::accept_ws(&listener, Some(common::TOKEN))
            .await
            .expect("websocket handshake");
        let session = common::start_session(
            ws,
            kill,
            vec![common::assigned_tunnel("web", "steady", "http")],
        )
        .await;

        let mut stream = session.mux.open().await.unwrap();
        write_frame(
            &mut stream,
            &StreamOpen::Http {
                tunnel: "web".into(),
                peer: None,
            },
        )
        .await
        .unwrap();
        stream
            .write_all(b"GET /nope HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8_lossy(&response).to_string()
    });

    let _ = common::wait_registered(&mut events).await;
    let response = tokio::time::timeout(Duration::from_secs(10), relay)
        .await
        .expect("relay timed out")
        .expect("relay task panicked");

    assert!(
        response.starts_with("HTTP/1.1 502 Bad Gateway"),
        "got: {response}"
    );
    assert!(
        response.contains("Content-Type: text/plain"),
        "got: {response}"
    );
    assert!(response.contains("Connection: close"), "got: {response}");
    assert!(
        response.contains(&format!("Failed to reach {target}")),
        "got: {response}"
    );

    loop {
        match common::next_event(&mut events).await {
            ClientEvent::LocalUnreachable {
                tunnel,
                target: t,
                error,
            } => {
                assert_eq!(tunnel, "web");
                assert_eq!(t, target);
                assert!(!error.is_empty());
                break;
            }
            _ => continue,
        }
    }

    shutdown_client(client, stop_tx).await;
}

/// Reconnect after the relay drops the socket, re-requesting the assigned name.
#[tokio::test]
async fn reconnects_and_remembers_assigned_name() {
    let (listener, relay_addr) = bind_relay().await;

    let (events_tx, mut events) = mpsc::channel(64);
    let (stop_tx, stop_rx) = oneshot::channel();
    let (relay_done_tx, relay_done_rx) = oneshot::channel::<()>();
    let cfg = exposed_config(
        relay_addr,
        vec![LocalTunnel::http("web", "127.0.0.1:9").with_name("asked")],
    );
    let client = tokio::spawn(run(cfg, events_tx, async move {
        let _ = stop_rx.await;
    }));

    let relay = tokio::spawn(async move {
        let (ws, kill) = common::accept_ws(&listener, Some(common::TOKEN))
            .await
            .expect("first handshake");
        let first = common::start_session(
            ws,
            kill,
            vec![common::assigned_tunnel("web", "steady", "http")],
        )
        .await;
        assert_eq!(first.specs[0].name.as_deref(), Some("asked"));

        // Let the client observe Registered before yanking the connection,
        // then drop it the way a relay restart would.
        tokio::time::sleep(Duration::from_millis(100)).await;
        first.kill.kill();
        drop(first);

        let (ws, kill) = common::accept_ws(&listener, Some(common::TOKEN))
            .await
            .expect("reconnect handshake");
        let second = common::start_session(
            ws,
            kill,
            vec![common::assigned_tunnel("web", "steady", "http")],
        )
        .await;
        assert_eq!(second.specs[0].name.as_deref(), Some("steady"));
        let _ = relay_done_rx.await;
        second.kill
    });

    // First registration, then a disconnect, then a second registration with
    // the remembered name.
    let (_, first_tunnels) = common::wait_registered(&mut events).await;
    assert_eq!(first_tunnels[0].name, "steady");

    let mut saw_disconnect = false;
    let mut saw_attempt_two = false;
    let second_tunnels = loop {
        match common::next_event(&mut events).await {
            ClientEvent::Disconnected { reason } => {
                saw_disconnect = true;
                assert!(!reason.is_empty());
            }
            ClientEvent::Connecting { attempt } => {
                if attempt >= 2 {
                    saw_attempt_two = true;
                }
            }
            ClientEvent::Registered { tunnels, .. } => break tunnels,
            _ => {}
        }
    };
    assert!(
        saw_disconnect,
        "expected a Disconnected event before reconnecting"
    );
    assert!(saw_attempt_two, "expected a reconnect attempt");

    // The second session's Register frame (asserted in the relay task) must
    // carry the assigned name; confirm via the event too.
    assert_eq!(second_tunnels[0].name, "steady");

    let _ = relay_done_tx.send(());
    let kill2 = tokio::time::timeout(Duration::from_secs(15), relay)
        .await
        .expect("relay timed out waiting for reconnect")
        .expect("relay task panicked");

    shutdown_client(client, stop_tx).await;
    assert!(
        common::wait_eof(&kill2, Duration::from_secs(5)).await,
        "client did not close the WebSocket"
    );
}

/// 401 is fatal and is never retried.
#[tokio::test]
async fn rejects_401_without_retrying() {
    let (listener, relay_addr) = bind_relay().await;

    let (events_tx, mut events) = mpsc::channel(16);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let mut cfg = ClientConfig::new(
        format!("http://{relay_addr}"),
        vec![LocalTunnel::http("web", "127.0.0.1:9")],
    );
    cfg.token = Some("wrong-token".into());
    cfg.reconnect = fast_policy();

    let client = tokio::spawn(run(cfg, events_tx, async move {
        let _ = stop_rx.await;
    }));

    let rejected = common::accept_ws(&listener, Some(common::TOKEN)).await;
    assert!(rejected.is_err(), "relay should reject the wrong token");

    let message = common::wait_fatal(&mut events).await;
    assert!(
        message.to_lowercase().contains("authentication failed"),
        "got: {message}"
    );

    // `run` returns after a fatal event; the shutdown sender is just dropped.
    drop(stop_tx);
    let result = tokio::time::timeout(Duration::from_secs(10), client)
        .await
        .expect("client did not stop after 401")
        .expect("client task panicked");
    assert!(result.is_ok());

    // No retry: the relay listener sees no second connection.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "client retried after a 401"
    );
}

/// run_connect end to end: local connection -> relay -> echo target.
#[tokio::test]
async fn connect_forwards_to_target_from_relay() {
    let (listener, relay_addr) = bind_relay().await;
    let echo = common::spawn_echo_server().await;

    let (events_tx, mut events) = mpsc::channel(16);
    let (stop_tx, stop_rx) = oneshot::channel();
    let mut cfg = ConnectConfig::new(
        format!("http://{relay_addr}"),
        echo.to_string(),
        "127.0.0.1:0".parse().unwrap(),
    );
    cfg.token = Some(common::TOKEN.to_string());
    cfg.reconnect = fast_policy();

    let client = tokio::spawn(run_connect(cfg, events_tx, async move {
        let _ = stop_rx.await;
    }));

    let listen_addr = loop {
        match common::next_event(&mut events).await {
            ClientEvent::Listening { addr } => break addr,
            ClientEvent::Fatal { message } => panic!("fatal: {message}"),
            _ => {}
        }
    };

    let relay = tokio::spawn(async move {
        let (ws, kill) = common::accept_ws(&listener, Some(common::TOKEN))
            .await
            .expect("websocket handshake");
        let mut session = common::start_session(ws, kill, Vec::new()).await;

        // The client registers no tunnels in connect mode.
        assert!(session.specs.is_empty());

        let mut stream = session.incoming.accept().await.expect("connect stream");
        let open: StreamOpen = read_frame(&mut stream).await.unwrap().unwrap();
        let target = match open {
            StreamOpen::Connect { target } => target,
            other => panic!("expected Connect, got {other:?}"),
        };

        let mut upstream = TcpStream::connect(&target).await.expect("dial target");
        write_frame(
            &mut stream,
            &ConnectReply {
                ok: true,
                error: None,
            },
        )
        .await
        .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
        session.kill
    });

    let mut local = TcpStream::connect(listen_addr).await.unwrap();
    local.write_all(b"ping through").await.unwrap();
    let mut echoed = [0u8; 12];
    local.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"ping through");

    drop(local);
    let kill = tokio::time::timeout(Duration::from_secs(10), relay)
        .await
        .expect("relay timed out")
        .expect("relay task panicked");

    shutdown_client(client, stop_tx).await;
    assert!(
        common::wait_eof(&kill, Duration::from_secs(5)).await,
        "client did not close the WebSocket"
    );
}
