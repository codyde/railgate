//! Scoped-token enforcement, per-tunnel basic auth/IP allowlists, and the
//! relay/token connect intersection.

mod support;

use std::path::PathBuf;
use std::time::Duration;

use http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use http::Method;
use railgate_client::{ClientEvent, ConnectConfig, ReconnectPolicy};
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

fn token_file(name: &str, contents: &str) -> PathBuf {
    let dir = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap().join("target-tmp"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("tokens-{}-{name}.json", std::process::id()));
    std::fs::write(&path, contents).unwrap();
    path
}

#[tokio::test]
async fn scoped_tokens_enforce_scopes_names_and_show_on_dashboard() {
    let tokens = token_file(
        "scopes",
        r#"[
            {"name":"ci","token":"ci-token","scopes":["http"],"names":["ci-*"]},
            {"name":"ops","token":"ops-token","scopes":["tcp","connect"]}
        ]"#,
    );
    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.tokens_file = Some(tokens.clone());
        cfg.tcp_ports = Some("61700-61720".to_string());
        cfg.tcp_host = Some("127.0.0.1".to_string());
    })
    .await;

    // http-only scoped token cannot register TCP.
    let err = try_connect_with_token(
        &relay,
        Some("ci-token"),
        vec![tcp_spec("tcp", Some("ci-db"), None)],
        "one",
    )
    .await
    .err()
    .expect("http-only token must not register tcp");
    assert!(err.contains("not allowed"), "unexpected error: {err}");

    // Name globs are enforced for explicit names.
    let err = try_connect_with_token(
        &relay,
        Some("ci-token"),
        vec![http_spec("web", Some("other"))],
        "one",
    )
    .await
    .err()
    .expect("name outside the token patterns must fail");
    assert!(err.contains("may not claim"), "unexpected error: {err}");

    // No name requested: the relay generates one matching the token globs.
    let tunnel = connect_tunnel_with_token(
        &relay,
        Some("ci-token"),
        vec![http_spec("web", None)],
        "one",
    )
    .await;
    let name = tunnel.registered[0].name.clone();
    assert!(name.starts_with("ci-"), "generated name: {name}");

    let (status, _, body) =
        http_request(relay.port, &relay.host(&name), Method::GET, "/hello", None).await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello");

    // Dashboard shows the token name, never the token.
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
    let entry = data["active"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["subdomain"] == name)
        .expect("tunnel on dashboard");
    assert_eq!(entry["token"], "ci");
    assert!(!serde_json::to_string(&data).unwrap().contains("ci-token"));

    // The tcp-scoped token works for TCP.
    let tcp = connect_tunnel_with_token(
        &relay,
        Some("ops-token"),
        vec![tcp_spec("tcp", None, None)],
        "two",
    )
    .await;
    assert_eq!(tcp.registered[0].kind, "tcp");

    relay.stop().await;
    let _ = std::fs::remove_file(tokens);
}

#[tokio::test]
async fn basic_auth_and_ip_allowlist_protect_http_tunnels() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(
        &relay,
        vec![http_spec_access(
            "web",
            Some("auth"),
            Some("user:pass"),
            &[],
        )],
        "one",
    )
    .await;
    let host = relay.host("auth");

    let (status, headers, body) =
        http_request(relay.port, &host, Method::GET, "/hello", None).await;
    assert_eq!(status, 401);
    assert_eq!(
        headers.get(WWW_AUTHENTICATE).unwrap(),
        "Basic realm=\"railgate\""
    );
    assert_eq!(&body[..], b"Unauthorized\n");

    let (status, _, _) = http_request_with_headers(
        relay.port,
        &host,
        Method::GET,
        "/hello",
        None,
        &[(AUTHORIZATION.as_str(), "Basic dXNlcjpub3Bl")],
    )
    .await;
    assert_eq!(status, 401);

    let (status, _, body) = http_request_with_headers(
        relay.port,
        &host,
        Method::GET,
        "/hello",
        None,
        &[(AUTHORIZATION.as_str(), "Basic dXNlcjpwYXNz")],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello");

    // IP allowlist: 127.0.0.1 is not in 203.0.113.0/24.
    let _ip_tunnel = connect_tunnel(
        &relay,
        vec![http_spec_access(
            "ip",
            Some("ip-only"),
            None,
            &["203.0.113.0/24"],
        )],
        "ip",
    )
    .await;
    let (status, _, _) = http_request(
        relay.port,
        &relay.host("ip-only"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 403);

    relay.stop().await;

    // With a trusted proxy, X-Forwarded-For decides.
    let relay = TestRelay::start_cfg(0, None, |cfg| cfg.trusted_proxy = true).await;
    let _tunnel = connect_tunnel(
        &relay,
        vec![http_spec_access(
            "ip",
            Some("xff"),
            None,
            &["203.0.113.0/24"],
        )],
        "ip",
    )
    .await;
    let host = relay.host("xff");
    let (status, _, _) = http_request_with_headers(
        relay.port,
        &host,
        Method::GET,
        "/hello",
        None,
        &[("x-forwarded-for", "203.0.113.9, 10.0.0.1")],
    )
    .await;
    assert_eq!(status, 200);

    let (status, _, _) = http_request_with_headers(
        relay.port,
        &host,
        Method::GET,
        "/hello",
        None,
        &[("x-forwarded-for", "198.51.100.1")],
    )
    .await;
    assert_eq!(status, 403);

    // Without trusted_proxy the same XFF is ignored.
    let untrusted = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(
        &untrusted,
        vec![http_spec_access(
            "ip",
            Some("untrusted-xff"),
            None,
            &["203.0.113.0/24"],
        )],
        "ip",
    )
    .await;
    let (status, _, _) = http_request_with_headers(
        untrusted.port,
        &untrusted.host("untrusted-xff"),
        Method::GET,
        "/hello",
        None,
        &[("x-forwarded-for", "203.0.113.9")],
    )
    .await;
    assert_eq!(status, 403);

    relay.stop().await;
    untrusted.stop().await;
}

#[tokio::test]
async fn tcp_allowlist_drops_disallowed_connections() {
    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.tcp_ports = Some("61730-61740".to_string());
        cfg.tcp_host = Some("127.0.0.1".to_string());
    })
    .await;
    let (_echo_addr, echo) = echo_server().await;
    let tunnel = connect_tunnel(
        &relay,
        vec![tcp_spec_access(
            "tcp",
            Some("tcp-ip"),
            None,
            &["203.0.113.0/24"],
        )],
        "tcp",
    )
    .await;
    let addr = tunnel.registered[0].tcp_addr.clone().unwrap();
    let mut socket = TcpStream::connect(&addr).await.unwrap();
    let _ = socket.write_all(b"x").await;
    let mut buf = [0u8; 1];
    let read = timeout(Duration::from_secs(2), socket.read(&mut buf)).await;
    match read {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        Ok(Ok(n)) => panic!("disallowed TCP connection got {n} bytes"),
        Err(_) => panic!("disallowed TCP connection was not dropped"),
    }

    echo.abort();
    relay.stop().await;
}

#[tokio::test]
async fn token_connect_scope_intersects_the_relay_allowlist() {
    let (allowed_addr, allowed_echo) = echo_server().await;
    let (denied_addr, denied_echo) = echo_server().await;
    let tokens = token_file(
        "connect",
        &format!(
            r#"[{{"name":"ci","token":"ci-token","scopes":["connect"],"connect_allow":["127.0.0.1:{}"]}}]"#,
            allowed_addr.port()
        ),
    );
    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.tokens_file = Some(tokens.clone());
        cfg.connect_allow = vec!["127.0.0.1:*".to_string()];
    })
    .await;
    let relay_url = format!("http://127.0.0.1:{}", relay.port);

    let mut allowed = spawn_connect(ConnectConfig {
        relay_url: relay_url.clone(),
        token: Some("ci-token".to_string()),
        target: allowed_addr.to_string(),
        listen: "127.0.0.1:0".parse().unwrap(),
        reconnect: fast_reconnect(),
        ca_file: None,
    });
    let listen = wait_listening(&mut allowed.events).await;
    let mut socket = TcpStream::connect(listen).await.unwrap();
    socket.write_all(b"scoped").await.unwrap();
    let mut echoed = vec![0u8; 6];
    socket.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"scoped");

    let mut denied = spawn_connect(ConnectConfig {
        relay_url,
        token: Some("ci-token".to_string()),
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
        error.contains("not allowed for token"),
        "unexpected error: {error}"
    );

    allowed.stop().await;
    denied.stop().await;
    allowed_echo.abort();
    denied_echo.abort();
    relay.stop().await;
    let _ = std::fs::remove_file(tokens);
}

fn fast_reconnect() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(50),
        max_delay: Duration::from_millis(200),
        max_attempts: 20,
        jitter: 0.0,
    }
}

struct RunningConnect {
    events: mpsc::Receiver<ClientEvent>,
    shutdown: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl RunningConnect {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = timeout(Duration::from_secs(10), self.task).await;
    }
}

fn spawn_connect(cfg: ConnectConfig) -> RunningConnect {
    let (tx, events) = mpsc::channel(64);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let token = shutdown.clone();
    let task = tokio::spawn(async move {
        railgate_client::run_connect(cfg, tx, token.cancelled_owned()).await
    });
    RunningConnect {
        events,
        shutdown,
        task,
    }
}

async fn wait_listening(events: &mut mpsc::Receiver<ClientEvent>) -> std::net::SocketAddr {
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.expect("client events") {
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
            match events.recv().await.expect("client events") {
                ClientEvent::ConnectFailed { error, .. } => return error,
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for connect failure")
}

async fn echo_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut reader, mut writer) = socket.into_split();
                let mut buf = vec![0u8; 16 * 1024];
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
            });
        }
    });
    (addr, task)
}
