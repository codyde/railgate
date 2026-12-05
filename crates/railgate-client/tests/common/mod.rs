//! Fake relay + local service helpers shared by the integration tests.
//!
//! The fake relay speaks `railgate-proto` directly: WebSocket handshake with a
//! bearer-token check, `WsByteStream`, `Mux` on `Side::Relay`, the control
//! stream, and relay-issued `StreamOpen` streams. Nothing here reimplements
//! the client under test.

#![allow(dead_code)]

use std::io::{ErrorKind, Read};
use std::net::{Shutdown, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use railgate_client::ClientEvent;
use railgate_proto::{
    read_frame, write_frame, ClientControl, Mux, MuxConfig, MuxIncoming, MuxStream,
    RegisteredTunnel, RelayControl, RelayInfo, Side, StreamOpen, TunnelSpec, WsByteStream,
    PROTOCOL_VERSION,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::{Response as HttpResponse, StatusCode};
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::{accept_hdr_async, WebSocketStream};

pub const TOKEN: &str = "test-token";

/// A hard kill switch for a relay-side TCP connection. `shutdown` from a
/// cloned fd tears the connection down the way a dropped relay would.
pub struct KillSwitch(std::net::TcpStream);

impl KillSwitch {
    pub fn kill(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }

    /// True once the peer has closed the TCP connection (after consuming any
    /// pending bytes such as a WebSocket close frame).
    pub fn is_eof(&self) -> bool {
        let mut buf = [0u8; 1024];
        loop {
            match self.0.peek(&mut buf) {
                Ok(0) => return true,
                Ok(_) => {
                    let _ = (&self.0).read(&mut buf);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
                Err(_) => return true,
            }
        }
    }
}

/// Accept one WebSocket connection, enforcing `Authorization: Bearer <token>`.
/// Returns `Err` (and lets tungstenite send the 401) when the token is wrong.
pub async fn accept_ws(
    listener: &TcpListener,
    expected_bearer: Option<&str>,
) -> Result<(WebSocketStream<TcpStream>, KillSwitch), WsError> {
    let (tcp, _) = listener.accept().await.expect("relay accept");
    tcp.set_nodelay(true).unwrap();

    // Keep a second fd so the test can kill the socket while the mux driver
    // owns the connection.
    let std_stream = tcp.into_std().unwrap();
    std_stream.set_nonblocking(true).unwrap();
    let kill = KillSwitch(std_stream.try_clone().unwrap());
    let tcp = TcpStream::from_std(std_stream).unwrap();

    let expected = expected_bearer.map(|t| format!("Bearer {t}"));
    let ws = accept_hdr_async(tcp, move |request: &Request, response: Response| {
        let authorized = match &expected {
            None => true,
            Some(expected) => {
                request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    == Some(expected.as_str())
            }
        };
        if authorized {
            Ok(response)
        } else {
            Err(HttpResponse::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body(None::<String>)
                .expect("build 401 response"))
        }
    })
    .await?;

    Ok((ws, kill))
}

/// A relay-side view of an established client session.
pub struct RelaySession {
    pub mux: Mux,
    pub incoming: MuxIncoming,
    pub control_reader: ReadHalf<MuxStream>,
    pub control_writer: WriteHalf<MuxStream>,
    /// The tunnel specs from the client's `Register` frame.
    pub specs: Vec<TunnelSpec>,
    pub kill: KillSwitch,
}

/// Consume the control stream, answer `Register` with `Registered`, and hand
/// back the split control stream for further frames.
pub async fn start_session(
    ws: WebSocketStream<TcpStream>,
    kill: KillSwitch,
    assigned: Vec<RegisteredTunnel>,
) -> RelaySession {
    let io = WsByteStream::new(ws);
    let (mux, mut incoming) = Mux::spawn(io, Side::Relay, MuxConfig::default());

    let mut control = incoming
        .accept()
        .await
        .expect("client opened the control stream");
    let open: StreamOpen = read_frame(&mut control).await.unwrap().unwrap();
    assert_eq!(open, StreamOpen::Control);

    let register: ClientControl = read_frame(&mut control).await.unwrap().unwrap();
    let specs = match register {
        ClientControl::Register {
            protocol_version,
            tunnels,
            ..
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            tunnels
        }
        other => panic!("expected Register, got {other:?}"),
    };

    write_frame(
        &mut control,
        &RelayControl::Registered {
            relay: relay_info(),
            tunnels: assigned,
        },
    )
    .await
    .unwrap();

    let (reader, writer) = tokio::io::split(control);
    RelaySession {
        mux,
        incoming,
        control_reader: reader,
        control_writer: writer,
        specs,
        kill,
    }
}

pub fn relay_info() -> RelayInfo {
    RelayInfo {
        version: "0.7.0-test".into(),
        base_domain: "test.local".into(),
        protocol: "http".into(),
        wildcard_tls: false,
    }
}

pub fn assigned_tunnel(id: &str, name: &str, kind: &str) -> RegisteredTunnel {
    if kind == "tcp" {
        RegisteredTunnel {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
            url: None,
            path_url: None,
            tcp_addr: Some("relay.test:20001".into()),
        }
    } else {
        RegisteredTunnel {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
            url: Some(format!("https://{name}.test.local")),
            path_url: Some(format!("https://relay.test/_t/{name}/")),
            tcp_addr: None,
        }
    }
}

// ── Event helpers ───────────────────────────────────────────────────────────

pub async fn next_event(rx: &mut mpsc::Receiver<ClientEvent>) -> ClientEvent {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("timed out waiting for a client event")
        .expect("client event channel closed")
}

pub async fn next_event_within(
    rx: &mut mpsc::Receiver<ClientEvent>,
    within: Duration,
) -> Option<ClientEvent> {
    tokio::time::timeout(within, rx.recv()).await.ok().flatten()
}

pub async fn wait_registered(
    rx: &mut mpsc::Receiver<ClientEvent>,
) -> (RelayInfo, Vec<RegisteredTunnel>) {
    loop {
        if let ClientEvent::Registered { relay, tunnels } = next_event(rx).await {
            return (relay, tunnels);
        }
    }
}

pub async fn wait_fatal(rx: &mut mpsc::Receiver<ClientEvent>) -> String {
    loop {
        if let ClientEvent::Fatal { message } = next_event(rx).await {
            return message;
        }
    }
}

pub async fn wait_eof(kill: &KillSwitch, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if kill.is_eof() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ── Local services ──────────────────────────────────────────────────────────

/// A one-shot HTTP server: reads one request head, writes `response`, closes.
pub async fn spawn_http_server(response: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let n = match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    request.extend_from_slice(&chunk[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = socket.write_all(response).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    addr
}

/// A TCP echo server used by the large-payload and connect tests.
pub async fn spawn_echo_server() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let (mut reader, mut writer) = socket.into_split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        }
    });
    addr
}

/// A port that was just free. Used for "nothing is listening here" tests.
pub async fn unused_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

pub fn shared<T>(value: T) -> Arc<T> {
    Arc::new(value)
}
